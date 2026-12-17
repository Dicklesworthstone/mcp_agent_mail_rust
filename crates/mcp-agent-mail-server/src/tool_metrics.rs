//! Background worker for tool metrics emission.
//!
//! Mirrors legacy Python `_worker_tool_metrics` in `http.py`:
//! - Periodically snapshots tool call/error counters and latency histograms
//! - Logs via structlog `tool.metrics` logger with `tool_metrics_snapshot` event
//! - Resets per-tool latency histograms each cycle for rolling-window view
//! - Logs slow tool warnings when any tool's p95 exceeds 500ms
//!
//! The worker runs on a dedicated OS thread with `std::thread::sleep` between
//! iterations, matching the pattern in `cleanup.rs` and `ack_ttl.rs`.

#![forbid(unsafe_code)]

use mcp_agent_mail_core::{Config, kpi_record_sample};
use mcp_agent_mail_db::DbConn;
use mcp_agent_mail_db::pool::DbPoolConfig;
use mcp_agent_mail_db::sqlmodel::Value;
use mcp_agent_mail_db::timestamps::now_micros;
use mcp_agent_mail_tools::{
    MetricsSnapshotEntry, reset_tool_latencies, slow_tools, tool_metrics_snapshot,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{info, warn};

/// Global shutdown flag for the tool metrics worker.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Worker handle for join-on-shutdown.
static WORKER: std::sync::LazyLock<Mutex<Option<std::thread::JoinHandle<()>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

const TOOL_METRICS_SNAPSHOTS_TABLE: &str = "tool_metrics_snapshots";
const METRICS_RETENTION_DAYS: i64 = 30;
const PRUNE_INTERVAL_TICKS: u64 = 60;
const METRICS_DB_BUSY_TIMEOUT_MS: u64 = 250;

#[derive(Debug, Clone)]
pub struct PersistedToolMetric {
    pub tool_name: String,
    pub calls: u64,
    pub errors: u64,
    pub cluster: String,
    pub complexity: String,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub is_slow: bool,
    pub collected_ts: i64,
}

/// Start the tool metrics emit worker (if enabled).
///
/// Must be called at most once. Subsequent calls are no-ops.
pub fn start(config: &Config) {
    if !config.tool_metrics_emit_enabled {
        return;
    }

    let mut worker = WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if worker
        .as_ref()
        .is_some_and(std::thread::JoinHandle::is_finished)
        && let Some(stale) = worker.take()
    {
        let _ = stale.join();
    }
    if worker.is_none() {
        let config = config.clone();
        SHUTDOWN.store(false, Ordering::Release);
        match std::thread::Builder::new()
            .name("tool-metrics-emit".into())
            .stack_size(mcp_agent_mail_core::worker_stack_size())
            .spawn(move || {
                metrics_loop(&config);
            }) {
            Ok(handle) => {
                *worker = Some(handle);
            }
            Err(err) => {
                drop(worker);
                warn!(
                    error = %err,
                    "failed to spawn tool metrics emit worker; continuing without metrics background emission"
                );
                return;
            }
        }
    }
    drop(worker);
}

pub(super) fn request_shutdown() {
    SHUTDOWN.store(true, Ordering::Release);
}

/// Signal the worker to stop and join any in-flight snapshot.
pub fn shutdown() {
    let mut worker = WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A concurrent start clears the flag under this same lock.
    request_shutdown();
    if let Some(handle) = worker.take() {
        let _ = handle.join();
    }
}

fn metrics_loop(config: &Config) {
    let interval = std::time::Duration::from_secs(config.tool_metrics_emit_interval_seconds.max(5));
    let startup_delay = interval.min(std::time::Duration::from_secs(8));
    let (mut conn, mut conn_epoch) = {
        // The lease must begin before the raw fd is opened, not merely before
        // the first DDL statement: promotion is a live-file rename.
        let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
        let epoch = mcp_agent_mail_db::write_barrier::promotion_epoch();
        let conn = open_metrics_connection(&config.database_url);
        if let Some(db) = conn.as_ref() {
            ensure_metrics_schema(db);
        }
        (conn, epoch)
    };
    // #219: a recovery promotion replaces the live file by rename; a raw
    // long-lived fd silently follows the old inode into quarantine and every
    // subsequent write lands in the forensic artifact. Track the promotion
    // epoch and reopen when it moves.
    let mut tick_index: u64 = 0;

    info!(
        interval_secs = interval.as_secs(),
        "tool metrics emit worker started"
    );

    if startup_delay > std::time::Duration::ZERO {
        info!(
            startup_delay_secs = startup_delay.as_secs(),
            "tool metrics worker startup delay engaged"
        );
        if sleep_with_shutdown(startup_delay) {
            return;
        }
    }

    loop {
        if SHUTDOWN.load(Ordering::Acquire) {
            info!("tool metrics emit worker shutting down");
            return;
        }

        // Record KPI samples continuously so analytics has baseline data,
        // even during low/no tool-call periods.
        kpi_record_sample();

        // Take a snapshot and emit if non-empty (legacy: only log if snapshot is truthy).
        let snapshot = tool_metrics_snapshot();
        if !snapshot.is_empty() {
            let collected_ts = now_micros();
            // Serialize snapshot to JSON for structured logging.
            // Matches legacy: structlog.get_logger("tool.metrics").info("tool_metrics_snapshot", tools=snapshot)
            match serde_json::to_value(&snapshot) {
                Ok(tools_json) => {
                    info!(
                        target: "tool.metrics",
                        event = "tool_metrics_snapshot",
                        tools = %tools_json,
                        tool_count = snapshot.len(),
                        "tool metrics snapshot"
                    );
                }
                Err(_) => {
                    // Best-effort; never crash.
                    info!(
                        target: "tool.metrics",
                        event = "tool_metrics_snapshot",
                        tool_count = snapshot.len(),
                        "tool metrics snapshot (serialization failed)"
                    );
                }
            }

            {
                // Read the epoch, reopen if needed, and persist under one
                // continuous lease. Checking the epoch before acquiring the
                // lease leaves a TOCTOU window in which promotion can rename
                // the file and the subsequent INSERT targets the old inode.
                let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
                let current_epoch = mcp_agent_mail_db::write_barrier::promotion_epoch();
                if conn.is_some() && current_epoch != conn_epoch {
                    info!(
                        target: "tool.metrics",
                        "reopening metrics connection after a database recovery promotion"
                    );
                    conn = None;
                }
                if conn.is_none() && (current_epoch != conn_epoch || tick_index.is_multiple_of(12))
                {
                    conn = open_metrics_connection(&config.database_url);
                    if let Some(db) = conn.as_ref() {
                        ensure_metrics_schema(db);
                    }
                    conn_epoch = current_epoch;
                }
                if let Some(db) = conn.as_ref() {
                    if let Err(err) = persist_snapshot_rows(db, collected_ts, &snapshot) {
                        warn!(
                            target: "tool.metrics",
                            error = %err,
                            "failed persisting tool metrics snapshot"
                        );
                    } else if tick_index.is_multiple_of(PRUNE_INTERVAL_TICKS) {
                        prune_old_snapshot_rows(db, collected_ts);
                    }
                }
            }

            // Emit slow tool warnings (p95 > 500ms).
            let slow = slow_tools();
            for entry in &slow {
                if let Some(lat) = &entry.latency {
                    warn!(
                        target: "tool.metrics",
                        event = "slow_tool_detected",
                        tool = entry.name.as_str(),
                        p95_ms = lat.p95_ms,
                        p99_ms = lat.p99_ms,
                        avg_ms = lat.avg_ms,
                        calls = entry.calls,
                        "slow tool detected: {} (p95={:.1}ms)",
                        entry.name,
                        lat.p95_ms,
                    );
                }
            }
        }

        // Rolling window: reset per-tool latency histograms so the next
        // snapshot reflects only the most recent interval.
        reset_tool_latencies();

        // Sleep in small increments to allow quick shutdown.
        let mut remaining = interval;
        while !remaining.is_zero() {
            if SHUTDOWN.load(Ordering::Acquire) {
                return;
            }
            let chunk = remaining.min(std::time::Duration::from_secs(1));
            std::thread::sleep(chunk);
            remaining = remaining.saturating_sub(chunk);
        }
        tick_index = tick_index.saturating_add(1);
    }
}

fn sleep_with_shutdown(duration: std::time::Duration) -> bool {
    let mut remaining = duration;
    while !remaining.is_zero() {
        if SHUTDOWN.load(Ordering::Acquire) {
            return true;
        }
        let chunk = remaining.min(std::time::Duration::from_secs(1));
        std::thread::sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
    false
}

fn open_metrics_connection(database_url: &str) -> Option<DbConn> {
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(database_url) {
        return None;
    }
    let cfg = DbPoolConfig {
        database_url: database_url.to_string(),
        ..Default::default()
    };
    let path = cfg.sqlite_path().ok()?;
    let path = crate::resolve_server_sync_sqlite_path(&path);
    crate::open_sync_db_connection_with_busy_timeout(
        &path,
        u32::try_from(METRICS_DB_BUSY_TIMEOUT_MS).unwrap_or(u32::MAX),
        "tool metrics background worker",
    )
    .ok()
}

// Callers must let the returned true read-only connection use ordinary Drop.
// `DbConnGuard`/`close_db_conn` are writable close paths and may checkpoint a
// live WAL even though these observers only issue SELECTs.
fn open_metrics_read_connection(
    database_url: &str,
) -> Option<mcp_agent_mail_db::GuardedReadOnlyConn> {
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(database_url) {
        return None;
    }
    let cfg = DbPoolConfig {
        database_url: database_url.to_string(),
        ..Default::default()
    };
    let path = cfg.sqlite_path().ok()?;
    let path = crate::resolve_server_sync_sqlite_path(&path);
    crate::open_read_only_sync_db_connection_with_busy_timeout(
        &path,
        u32::try_from(METRICS_DB_BUSY_TIMEOUT_MS).unwrap_or(u32::MAX),
        "tool metrics read-only observer",
    )
    .ok()
}

fn ensure_metrics_schema(conn: &DbConn) {
    let _ = conn.execute_sync(
        "CREATE TABLE IF NOT EXISTS tool_metrics_snapshots (\
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             collected_ts INTEGER NOT NULL, \
             tool_name TEXT NOT NULL, \
             calls INTEGER NOT NULL DEFAULT 0, \
             errors INTEGER NOT NULL DEFAULT 0, \
             cluster TEXT NOT NULL DEFAULT '', \
             capabilities_json TEXT NOT NULL DEFAULT '[]', \
             complexity TEXT NOT NULL DEFAULT 'unknown', \
             latency_avg_ms REAL, \
             latency_min_ms REAL, \
             latency_max_ms REAL, \
             latency_p50_ms REAL, \
             latency_p95_ms REAL, \
             latency_p99_ms REAL, \
             latency_is_slow INTEGER NOT NULL DEFAULT 0\
         )",
        &[],
    );
    let _ = conn.execute_sync(
        "CREATE INDEX IF NOT EXISTS idx_tool_metrics_snapshots_tool_ts \
         ON tool_metrics_snapshots(tool_name, collected_ts DESC)",
        &[],
    );
    let _ = conn.execute_sync(
        "CREATE INDEX IF NOT EXISTS idx_tool_metrics_snapshots_collected_ts \
         ON tool_metrics_snapshots(collected_ts)",
        &[],
    );
}

#[allow(clippy::cast_possible_wrap)]
const fn i64_from_u64_saturating(value: u64) -> i64 {
    if value > i64::MAX as u64 {
        i64::MAX
    } else {
        value as i64
    }
}

fn persist_snapshot_rows(
    conn: &DbConn,
    collected_ts: i64,
    snapshot: &[MetricsSnapshotEntry],
) -> Result<(), String> {
    if snapshot.is_empty() {
        return Ok(());
    }
    let sql = "INSERT INTO tool_metrics_snapshots (\
                 collected_ts, tool_name, calls, errors, cluster, capabilities_json, complexity, \
                 latency_avg_ms, latency_min_ms, latency_max_ms, latency_p50_ms, latency_p95_ms, latency_p99_ms, latency_is_slow\
               ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";

    // Metrics persistence is best-effort observability. Use a deferred
    // transaction so we do not grab a write lock before the first insert, and
    // pair it with a fast busy timeout on the metrics connection so normal tool
    // traffic wins immediately under contention.
    conn.execute_sync("BEGIN", &[]).map_err(|e| e.to_string())?;

    for entry in snapshot {
        let capabilities_json =
            serde_json::to_string(&entry.capabilities).unwrap_or_else(|_| "[]".to_string());
        let latency = entry.latency.as_ref();
        let params = vec![
            Value::BigInt(collected_ts),
            Value::Text(entry.name.clone()),
            Value::BigInt(i64_from_u64_saturating(entry.calls)),
            Value::BigInt(i64_from_u64_saturating(entry.errors)),
            Value::Text(entry.cluster.clone()),
            Value::Text(capabilities_json),
            Value::Text(entry.complexity.clone()),
            latency.map_or(Value::Null, |lat| Value::Double(lat.avg_ms)),
            latency.map_or(Value::Null, |lat| Value::Double(lat.min_ms)),
            latency.map_or(Value::Null, |lat| Value::Double(lat.max_ms)),
            latency.map_or(Value::Null, |lat| Value::Double(lat.p50_ms)),
            latency.map_or(Value::Null, |lat| Value::Double(lat.p95_ms)),
            latency.map_or(Value::Null, |lat| Value::Double(lat.p99_ms)),
            Value::BigInt(i64::from(latency.is_some_and(|lat| lat.is_slow))),
        ];
        if let Err(e) = conn.execute_sync(sql, &params) {
            let _ = conn.execute_sync("ROLLBACK", &[]);
            return Err(e.to_string());
        }
    }
    if let Err(err) = conn.execute_sync("COMMIT", &[]) {
        let _ = conn.execute_sync("ROLLBACK", &[]);
        return Err(err.to_string());
    }
    Ok(())
}

fn prune_old_snapshot_rows(conn: &DbConn, collected_ts: i64) {
    let cutoff = collected_ts.saturating_sub(METRICS_RETENTION_DAYS * 86_400_000_000);
    let _ = conn.execute_sync(
        "DELETE FROM tool_metrics_snapshots WHERE collected_ts < ?",
        &[Value::BigInt(cutoff)],
    );
}

fn decode_metric_row(row: &mcp_agent_mail_db::sqlmodel_core::Row) -> Option<PersistedToolMetric> {
    let collected_ts = row.get_named::<i64>("collected_ts").ok().unwrap_or(0);
    let tool_name = row
        .get_named::<String>("tool_name")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| unknown_tool_label(collected_ts));
    let calls = row
        .get_named::<i64>("calls")
        .ok()
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0);
    let errors = row
        .get_named::<i64>("errors")
        .ok()
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0);
    let cluster = row
        .get_named::<String>("cluster")
        .ok()
        .unwrap_or_else(|| "unknown".to_string());
    let complexity = row
        .get_named::<String>("complexity")
        .ok()
        .unwrap_or_else(|| "unknown".to_string());
    let avg_ms = row.get_named::<f64>("latency_avg_ms").ok().unwrap_or(0.0);
    let p50_ms = row.get_named::<f64>("latency_p50_ms").ok().unwrap_or(0.0);
    let p95_ms = row.get_named::<f64>("latency_p95_ms").ok().unwrap_or(0.0);
    let p99_ms = row.get_named::<f64>("latency_p99_ms").ok().unwrap_or(0.0);
    let is_slow = row
        .get_named::<i64>("latency_is_slow")
        .is_ok_and(|v| v != 0);

    Some(PersistedToolMetric {
        tool_name,
        calls,
        errors,
        cluster,
        complexity,
        avg_ms,
        p50_ms,
        p95_ms,
        p99_ms,
        is_slow,
        collected_ts,
    })
}

fn unknown_tool_label(collected_ts: i64) -> String {
    if collected_ts > 0 {
        format!("[unknown-tool-{collected_ts}]")
    } else {
        "[unknown-tool]".to_string()
    }
}

fn is_missing_metrics_table_error(err: &impl std::fmt::Display) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("no such table") && msg.contains(TOOL_METRICS_SNAPSHOTS_TABLE)
}

#[must_use]
pub fn load_latest_persisted_metrics(database_url: &str, limit: usize) -> Vec<PersistedToolMetric> {
    let Some(conn) = open_metrics_read_connection(database_url) else {
        return Vec::new();
    };
    let limit_i64 = i64::try_from(limit.clamp(1, 2_000)).unwrap_or(200);
    let sql = "SELECT s.tool_name, s.calls, s.errors, s.cluster, s.complexity, \
                      s.latency_avg_ms, s.latency_p50_ms, s.latency_p95_ms, s.latency_p99_ms, \
                      s.latency_is_slow, s.collected_ts \
               FROM tool_metrics_snapshots s \
               JOIN ( \
                    SELECT tool_name, MAX(collected_ts) AS max_ts \
                    FROM tool_metrics_snapshots \
                    GROUP BY tool_name \
               ) latest \
                 ON latest.tool_name = s.tool_name AND latest.max_ts = s.collected_ts \
               ORDER BY s.calls DESC, s.tool_name ASC \
               LIMIT ?";
    let rows = match conn.query_sync(sql, &[Value::BigInt(limit_i64)]) {
        Ok(rows) => rows,
        // Read-only observers must not create schema in the live mailbox.
        Err(err) if is_missing_metrics_table_error(&err) => Vec::new(),
        Err(_) => Vec::new(),
    };
    rows.iter().filter_map(decode_metric_row).collect()
}

#[must_use]
pub fn persisted_metric_store_size(database_url: &str) -> u64 {
    let Some(conn) = open_metrics_read_connection(database_url) else {
        return 0;
    };
    let sql = format!("SELECT COUNT(*) AS c FROM {TOOL_METRICS_SNAPSHOTS_TABLE}");
    let rows = match conn.query_sync(&sql, &[]) {
        Ok(rows) => rows,
        // Read-only observers must not create schema in the live mailbox.
        Err(err) if is_missing_metrics_table_error(&err) => Vec::new(),
        Err(_) => Vec::new(),
    };
    rows.into_iter()
        .next()
        .and_then(|row| row.get_named::<i64>("c").ok())
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_agent_mail_tools::{
        record_call, record_error, record_latency, reset_tool_latencies, reset_tool_metrics,
        slow_tools,
    };

    static METRICS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Acquire the test lock, recovering from poison if a previous test panicked.
    fn lock_metrics_test() -> std::sync::MutexGuard<'static, ()> {
        METRICS_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn snapshot_structure_and_ordering() {
        // Record some activity.
        record_call("whois");
        record_call("send_message");
        record_call("send_message");
        record_error("send_message");
        record_call("health_check");

        let snapshot = tool_metrics_snapshot();
        assert!(!snapshot.is_empty());

        // Verify alphabetical ordering.
        for window in snapshot.windows(2) {
            assert!(
                window[0].name <= window[1].name,
                "snapshot not sorted: {} > {}",
                window[0].name,
                window[1].name
            );
        }

        // Verify required fields are present.
        for entry in &snapshot {
            assert_ne!(entry.name, "");
            assert_ne!(entry.cluster, "");
            assert_ne!(entry.complexity, "");
        }
    }

    #[test]
    fn snapshot_json_serializable() {
        record_call("fetch_inbox");
        let snapshot = tool_metrics_snapshot();
        let json = serde_json::to_value(&snapshot);
        assert!(json.is_ok(), "snapshot should be JSON-serializable");

        let arr = json.unwrap();
        assert!(arr.is_array());
        if let Some(first) = arr.as_array().and_then(|a| a.first()) {
            assert!(first.get("name").is_some());
            assert!(first.get("calls").is_some());
            assert!(first.get("errors").is_some());
            assert!(first.get("cluster").is_some());
            assert!(first.get("capabilities").is_some());
            assert!(first.get("complexity").is_some());
        }
    }

    #[test]
    fn worker_disabled_by_default() {
        let config = Config::from_env();
        // Default config has tool_metrics_emit_enabled = false.
        // start() should be a no-op.
        assert!(!config.tool_metrics_emit_enabled);
    }

    #[test]
    fn snapshot_includes_latest_latency_bucket() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        record_call("send_message");
        record_latency("send_message", 800_000); // 800ms

        let snapshot = tool_metrics_snapshot();
        let entry = snapshot
            .iter()
            .find(|e| e.name == "send_message")
            .expect("send_message present in snapshot");
        let latency = entry.latency.as_ref().expect("latency should be captured");
        assert!(latency.is_slow);
        assert!(latency.p95_ms >= 500.0, "p95 should cross slow threshold");
    }

    #[test]
    fn reset_clears_latency_histograms_between_snapshots() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        record_call("send_message");
        record_latency("send_message", 200_000);
        let before = tool_metrics_snapshot();
        let before_entry = before
            .iter()
            .find(|e| e.name == "send_message")
            .expect("send_message present");
        assert!(before_entry.latency.is_some());

        reset_tool_latencies();

        let after = tool_metrics_snapshot();
        let after_entry = after
            .iter()
            .find(|e| e.name == "send_message")
            .expect("send_message present after reset");
        assert_eq!(
            after_entry.calls, 1,
            "call counters should remain after latency reset"
        );
        assert!(
            after_entry.latency.is_none(),
            "latency histogram should be cleared while call count remains"
        );
    }

    #[test]
    fn slow_tools_only_reports_tools_above_threshold() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        record_call("health_check");
        record_latency("health_check", 200_000); // 200ms

        record_call("send_message");
        record_latency("send_message", 800_000); // 800ms

        let slow = slow_tools();
        assert!(
            slow.iter().any(|e| e.name == "send_message"),
            "send_message should be flagged as slow"
        );
        assert!(
            !slow.iter().any(|e| e.name == "health_check"),
            "health_check should not be flagged as slow"
        );
    }

    #[test]
    fn empty_snapshot_after_full_reset() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        // No calls recorded → snapshot should be empty.
        let snapshot = tool_metrics_snapshot();
        assert!(
            snapshot.is_empty(),
            "snapshot should be empty after full reset with no new calls"
        );
    }

    #[test]
    fn call_then_error_both_tracked() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        record_call("fetch_inbox");
        record_error("fetch_inbox");

        let snapshot = tool_metrics_snapshot();
        let entry = snapshot
            .iter()
            .find(|e| e.name == "fetch_inbox")
            .expect("tool should appear in snapshot after call+error");
        assert!(entry.calls >= 1, "call count should be positive");
        assert!(entry.errors >= 1, "error count should be positive");
    }

    #[test]
    fn multiple_tools_all_present_and_sorted() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        let tools = ["whois", "send_message", "health_check", "fetch_inbox"];
        for name in &tools {
            record_call(name);
            record_latency(name, 100_000);
        }

        let snapshot = tool_metrics_snapshot();
        // All tools should be present.
        for name in &tools {
            assert!(
                snapshot.iter().any(|e| e.name == *name),
                "{name} should appear in snapshot"
            );
        }
        // Sorted alphabetically.
        for window in snapshot.windows(2) {
            assert!(
                window[0].name <= window[1].name,
                "not sorted: {} > {}",
                window[0].name,
                window[1].name
            );
        }
    }

    #[test]
    fn slow_tools_empty_when_all_fast() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        record_call("health_check");
        record_latency("health_check", 50_000); // 50ms — well under 500ms threshold

        let slow = slow_tools();
        assert!(
            !slow.iter().any(|e| e.name == "health_check"),
            "50ms tool should not be flagged slow"
        );
    }

    #[test]
    fn concurrent_record_calls_accumulate_counts() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        let threads = 8usize;
        let per_thread = 25usize;
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                std::thread::spawn(move || {
                    for i in 0..per_thread {
                        record_call("health_check");
                        if i % 5 == 0 {
                            record_error("health_check");
                        }
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("thread join");
        }

        let snapshot = tool_metrics_snapshot();
        let entry = snapshot
            .iter()
            .find(|e| e.name == "health_check")
            .expect("health_check present");
        let expected_calls = u64::try_from(threads * per_thread).unwrap();
        let expected_errors = u64::try_from(threads * 5).unwrap();
        // Use >= instead of == because parallel tests in other crates may
        // also record health_check calls with their own locks. The key
        // invariant is that our concurrent calls all accumulate.
        assert!(
            entry.calls >= expected_calls,
            "expected at least {expected_calls} calls, got {}",
            entry.calls
        );
        assert!(
            entry.errors >= expected_errors,
            "expected at least {expected_errors} errors, got {}",
            entry.errors
        );
    }

    #[test]
    fn persists_and_loads_latest_snapshots() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("tool_metrics_snapshots.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open metrics sqlite");
        ensure_metrics_schema(&conn);

        record_call("send_message");
        record_call("send_message");
        record_error("send_message");
        record_latency("send_message", 800_000);

        let snapshot = tool_metrics_snapshot();
        persist_snapshot_rows(&conn, now_micros(), &snapshot).expect("persist snapshot");
        drop(conn);

        let rows = load_latest_persisted_metrics(&database_url, 50);
        let row = rows
            .iter()
            .find(|r| r.tool_name == "send_message")
            .expect("send_message persisted");
        assert!(row.calls >= 2);
        assert!(row.errors >= 1);
        assert!(row.p95_ms >= 500.0);
        assert!(row.collected_ts > 0);
    }

    // ── br-3h13: Additional tool_metrics.rs test coverage ──────────

    #[test]
    fn open_metrics_connection_follows_the_relative_authority_for_a_missing_relative_database_url()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let absolute_db = dir.path().join("tool_metrics_fallback.sqlite3");
        let absolute_db_str = absolute_db.to_string_lossy().into_owned();
        let absolute_conn = DbConn::open_file(&absolute_db_str).expect("open absolute db");
        absolute_conn
            .execute_raw("CREATE TABLE seed(id INTEGER PRIMARY KEY)")
            .expect("create seed table");
        drop(absolute_conn);

        let relative_path = std::path::PathBuf::from(absolute_db_str.trim_start_matches('/'));
        if let Some(parent) = relative_path.parent() {
            std::fs::create_dir_all(parent).expect("create relative parent");
        }
        assert!(
            !relative_path.exists(),
            "fixture requires a missing relative target next to an absolute decoy"
        );

        // `sqlite://rel` is the host-less relative spelling. The metrics worker
        // must persist into the same database the runtime authority resolves
        // (the missing relative target), never into the absolute file that
        // happens to share the suffix (br-z73au).
        let database_url = format!("sqlite://{}", relative_path.display());
        let conn = open_metrics_connection(&database_url).expect("open metrics db");
        conn.execute_raw("CREATE TABLE marker(id INTEGER PRIMARY KEY)")
            .expect("create marker table through the metrics connection");
        drop(conn);

        assert!(
            relative_path.exists(),
            "the metrics connection must create the configured relative target"
        );

        let verify_conn = DbConn::open_file(&absolute_db_str).expect("reopen absolute db");
        let rows = verify_conn
            .query_sync(
                "SELECT COUNT(*) AS count FROM sqlite_master WHERE type = 'table' AND name = 'marker'",
                &[],
            )
            .expect("query sqlite_master");
        assert_eq!(
            rows[0].get_named::<i64>("count").unwrap_or(0),
            0,
            "the absolute decoy must not receive the metrics write"
        );
    }

    #[test]
    fn i64_from_u64_saturating_boundaries() {
        assert_eq!(i64_from_u64_saturating(0), 0);
        assert_eq!(i64_from_u64_saturating(1), 1);
        assert_eq!(i64_from_u64_saturating(i64::MAX as u64), i64::MAX);
        assert_eq!(i64_from_u64_saturating(i64::MAX as u64 + 1), i64::MAX);
        assert_eq!(i64_from_u64_saturating(u64::MAX), i64::MAX);
    }

    #[test]
    fn persisted_tool_metric_clone_and_debug() {
        let metric = PersistedToolMetric {
            tool_name: "send_message".to_string(),
            calls: 42,
            errors: 3,
            cluster: "messaging".to_string(),
            complexity: "medium".to_string(),
            avg_ms: 150.5,
            p50_ms: 120.0,
            p95_ms: 300.0,
            p99_ms: 500.0,
            is_slow: false,
            collected_ts: 1_000_000,
        };
        let cloned = metric.clone();
        assert_eq!(cloned.tool_name, "send_message");
        assert_eq!(cloned.calls, 42);
        assert_eq!(cloned.errors, 3);
        assert!(!cloned.is_slow);
        let debug = format!("{metric:?}");
        assert!(debug.contains("send_message"));
    }

    #[test]
    fn ensure_metrics_schema_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("idempotent_schema.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open");
        // Call twice — should not error
        ensure_metrics_schema(&conn);
        ensure_metrics_schema(&conn);
        // Verify table exists by querying it
        let rows = conn
            .query_sync("SELECT COUNT(*) AS c FROM tool_metrics_snapshots", &[])
            .expect("query should work");
        assert!(!rows.is_empty());
    }

    #[test]
    fn persist_snapshot_rows_empty_is_noop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("empty_persist.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open");
        ensure_metrics_schema(&conn);
        // Persisting empty snapshot should succeed silently
        persist_snapshot_rows(&conn, now_micros(), &[]).expect("empty persist");
        let count = persisted_metric_store_size(&database_url);
        assert_eq!(count, 0);
    }

    #[test]
    fn prune_old_snapshot_rows_removes_old_data() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("prune_test.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open");
        ensure_metrics_schema(&conn);

        record_call("fetch_inbox");
        record_latency("fetch_inbox", 100_000);
        let snapshot = tool_metrics_snapshot();

        // Insert with a very old timestamp (1 day old in micros)
        let old_ts = now_micros() - 86_400_000_000 * (METRICS_RETENTION_DAYS + 1);
        persist_snapshot_rows(&conn, old_ts, &snapshot).expect("persist old");

        // Verify via the same connection to avoid cross-connection visibility issues.
        let before = conn
            .query_sync("SELECT COUNT(*) AS c FROM tool_metrics_snapshots", &[])
            .expect("count query")
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("c").ok())
            .unwrap_or(0);
        assert!(before >= 1, "expected at least 1 row, got {before}");

        // Prune with current timestamp
        prune_old_snapshot_rows(&conn, now_micros());

        let after = conn
            .query_sync("SELECT COUNT(*) AS c FROM tool_metrics_snapshots", &[])
            .expect("count query")
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("c").ok())
            .unwrap_or(0);
        assert!(
            after < before,
            "old rows should have been pruned: before={before}, after={after}"
        );
    }

    #[test]
    fn load_latest_persisted_metrics_memory_db_returns_empty() {
        let result = load_latest_persisted_metrics("sqlite:///:memory:", 50);
        assert!(result.is_empty());
    }

    #[test]
    fn persisted_metric_store_size_memory_db_returns_zero() {
        assert_eq!(persisted_metric_store_size("sqlite:///:memory:"), 0);
    }

    #[test]
    fn load_latest_persisted_metrics_missing_table_is_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("missing_metrics_table_read_only.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open");

        let rows = load_latest_persisted_metrics(&database_url, 50);
        assert!(rows.is_empty(), "missing table should read as empty");

        let schema_count = conn
            .query_sync(
                "SELECT COUNT(*) AS c FROM sqlite_master \
                 WHERE type = 'table' AND name = 'tool_metrics_snapshots'",
                &[],
            )
            .expect("query sqlite_master")
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("c").ok())
            .unwrap_or_default();
        assert_eq!(
            schema_count, 0,
            "read-only load must not create tool_metrics_snapshots"
        );
    }

    #[test]
    fn persisted_metric_store_size_missing_table_is_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("missing_metrics_store_size_read_only.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open");

        assert_eq!(
            persisted_metric_store_size(&database_url),
            0,
            "missing table should report zero persisted samples"
        );

        let schema_count = conn
            .query_sync(
                "SELECT COUNT(*) AS c FROM sqlite_master \
                 WHERE type = 'table' AND name = 'tool_metrics_snapshots'",
                &[],
            )
            .expect("query sqlite_master")
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("c").ok())
            .unwrap_or_default();
        assert_eq!(
            schema_count, 0,
            "read-only store-size check must not create tool_metrics_snapshots"
        );
    }

    #[test]
    fn missing_metrics_table_error_detection_matches_target_table() {
        assert!(is_missing_metrics_table_error(
            &"no such table: tool_metrics_snapshots"
        ));
        assert!(!is_missing_metrics_table_error(&"no such table: messages"));
        assert!(!is_missing_metrics_table_error(&"database is locked"));
    }

    #[test]
    fn metrics_connection_uses_fast_busy_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("busy_timeout.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open");

        let configured = conn
            .query_sync("PRAGMA busy_timeout", &[])
            .expect("pragma query")
            .into_iter()
            .next()
            .and_then(|row| {
                row.get_named::<i64>("timeout")
                    .ok()
                    .or_else(|| row.get_as(0).ok())
            })
            .unwrap_or_default();
        assert_eq!(
            configured,
            i64::try_from(METRICS_DB_BUSY_TIMEOUT_MS).unwrap_or(i64::MAX)
        );
    }

    #[test]
    fn metrics_observer_connection_is_engine_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("read_only_metrics_observer.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let seed = open_metrics_connection(&database_url).expect("open seed metrics database");
        seed.execute_raw("CREATE TABLE marker(id INTEGER PRIMARY KEY)")
            .expect("create seed marker");
        drop(seed);

        let observer =
            open_metrics_read_connection(&database_url).expect("open read-only metrics observer");
        let write_result = observer.execute_raw("CREATE TABLE forbidden_write(id INTEGER)");
        assert!(
            write_result.is_err(),
            "metrics observer must be engine-enforced read-only"
        );
        let marker_count = observer
            .query_sync(
                "SELECT COUNT(*) AS c FROM sqlite_master WHERE type = 'table' AND name = 'marker'",
                &[],
            )
            .expect("query marker through read-only observer")
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("c").ok())
            .unwrap_or_default();
        assert_eq!(marker_count, 1);
    }

    #[cfg(all(not(target_arch = "wasm32"), any(unix, windows)))]
    #[test]
    fn persisted_metric_readers_do_not_checkpoint_live_wal_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("read_only_metrics_drop.sqlite3");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open metrics WAL fixture");
        ensure_metrics_schema(&conn);
        conn.execute_raw("PRAGMA journal_mode = WAL;")
            .expect("enable metrics fixture WAL mode");
        conn.execute_raw("PRAGMA wal_autocheckpoint = 0;")
            .expect("disable metrics fixture autocheckpoint");
        conn.execute_raw(
            "INSERT INTO tool_metrics_snapshots (\
                 collected_ts, tool_name, calls, errors, cluster, capabilities_json, complexity, \
                 latency_is_slow\
             ) VALUES (123, 'checkpoint_sentinel', 1, 0, 'test', '[]', 'low', 0);",
        )
        .expect("write metrics checkpoint sentinel");
        // Ordinary writer Drop deliberately leaves committed WAL frames for
        // both public read-only observer teardowns below to preserve.
        drop(conn);

        let wal_path = db_path.with_file_name(format!(
            "{}-wal",
            db_path.file_name().unwrap_or_default().to_string_lossy()
        ));
        let primary_before = std::fs::read(&db_path).expect("snapshot metrics primary");
        let wal_before = std::fs::read(&wal_path).expect("snapshot metrics WAL");
        assert!(
            wal_before.len() > mcp_agent_mail_db::pool::SQLITE_WAL_HEADER_BYTES as usize,
            "fixture must retain committed frames that a checkpointing close would consume"
        );

        let rows = load_latest_persisted_metrics(&database_url, 50);
        assert!(
            rows.iter()
                .any(|row| row.tool_name == "checkpoint_sentinel"),
            "read-only metric loader must observe the committed WAL row"
        );
        assert_eq!(
            std::fs::read(&db_path).expect("read metrics primary after loader"),
            primary_before,
            "metric-loader teardown must not checkpoint frames into the primary"
        );
        assert_eq!(
            std::fs::read(&wal_path).expect("read metrics WAL after loader"),
            wal_before,
            "metric-loader teardown must not checkpoint or truncate the WAL"
        );

        assert_eq!(persisted_metric_store_size(&database_url), 1);
        assert_eq!(
            std::fs::read(&db_path).expect("read metrics primary after store-size observer"),
            primary_before,
            "store-size teardown must not checkpoint frames into the primary"
        );
        assert_eq!(
            std::fs::read(&wal_path).expect("read metrics WAL after store-size observer"),
            wal_before,
            "store-size teardown must not checkpoint or truncate the WAL"
        );
    }

    #[test]
    fn persist_snapshot_rows_rolls_back_after_commit_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("commit_failure.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open");
        ensure_metrics_schema(&conn);
        conn.execute_raw("PRAGMA foreign_keys = ON;")
            .expect("enable foreign keys");
        conn.execute_raw("CREATE TABLE parents (id INTEGER PRIMARY KEY)")
            .expect("create parents");
        conn.execute_raw(
            "CREATE TABLE child_refs (\
                 id INTEGER PRIMARY KEY, \
                 parent_id INTEGER NOT NULL, \
                 FOREIGN KEY(parent_id) REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED\
             )",
        )
        .expect("create child_refs");
        conn.execute_raw(
            "CREATE TRIGGER tool_metrics_snapshots_commit_guard \
             AFTER INSERT ON tool_metrics_snapshots \
             BEGIN \
               INSERT INTO child_refs (parent_id) VALUES (1); \
             END;",
        )
        .expect("create trigger");

        let snapshot = vec![MetricsSnapshotEntry {
            name: "send_message".to_string(),
            calls: 1,
            errors: 0,
            rejections: 0,
            cluster: "messaging".to_string(),
            capabilities: Vec::new(),
            complexity: "simple".to_string(),
            latency: None,
        }];

        let first = persist_snapshot_rows(&conn, 1, &snapshot).expect_err("commit should fail");
        assert!(
            first.contains("FOREIGN KEY") || first.contains("foreign key"),
            "unexpected error: {first}"
        );

        conn.execute_raw("DROP TRIGGER tool_metrics_snapshots_commit_guard")
            .expect("drop trigger");
        conn.execute_raw("INSERT INTO parents (id) VALUES (1)")
            .expect("insert parent");

        persist_snapshot_rows(&conn, 2, &snapshot).expect("connection should recover");

        let count = conn
            .query_sync("SELECT COUNT(*) AS cnt FROM tool_metrics_snapshots", &[])
            .expect("count rows")
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("cnt").ok())
            .unwrap_or_default();
        assert_eq!(count, 1, "failed transaction should have been rolled back");
    }

    #[test]
    fn load_latest_persisted_metrics_respects_limit() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("limit_test.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open");
        ensure_metrics_schema(&conn);

        // Record multiple known tools (record_call rejects unknown names)
        for tool in [
            "send_message",
            "fetch_inbox",
            "health_check",
            "whois",
            "search_messages",
        ] {
            record_call(tool);
            record_latency(tool, 50_000);
        }
        let snapshot = tool_metrics_snapshot();
        persist_snapshot_rows(&conn, now_micros(), &snapshot).expect("persist");
        drop(conn);

        let limited = load_latest_persisted_metrics(&database_url, 2);
        assert!(
            limited.len() <= 2,
            "should respect limit, got {}",
            limited.len()
        );
    }

    #[test]
    fn load_latest_persisted_metrics_preserves_blank_tool_name_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("blank_tool_name.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open");
        ensure_metrics_schema(&conn);
        conn.execute_sync(
            "INSERT INTO tool_metrics_snapshots (
                 collected_ts, tool_name, calls, errors, cluster, capabilities_json, complexity,
                 latency_avg_ms, latency_min_ms, latency_max_ms, latency_p50_ms, latency_p95_ms, latency_p99_ms,
                 latency_is_slow
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            &[
                Value::BigInt(123),
                Value::Text(String::new()),
                Value::BigInt(7),
                Value::BigInt(1),
                Value::Text("unknown".to_string()),
                Value::Text("[]".to_string()),
                Value::Text("unknown".to_string()),
                Value::Double(1.0),
                Value::Double(1.0),
                Value::Double(1.0),
                Value::Double(1.0),
                Value::Double(1.0),
                Value::Double(1.0),
                Value::BigInt(0),
            ],
        )
        .expect("insert malformed persisted row");
        drop(conn);

        let rows = load_latest_persisted_metrics(&database_url, 50);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tool_name, "[unknown-tool-123]");
        assert_eq!(rows[0].calls, 7);
    }

    #[test]
    fn persisted_store_size_counts_rows() {
        let _guard = lock_metrics_test();
        reset_tool_metrics();

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("tool_metrics_store_size.db");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open metrics sqlite");
        ensure_metrics_schema(&conn);

        record_call("health_check");
        record_latency("health_check", 10_000);
        let snapshot = tool_metrics_snapshot();
        persist_snapshot_rows(&conn, now_micros(), &snapshot).expect("persist snapshot");

        // Drop the writer connection so FrankenConnection flushes data to disk
        // before a second connection reads it.
        drop(conn);

        let count = persisted_metric_store_size(&database_url);
        assert!(count >= 1);
    }

    /// GH#372: exercise the worker's real transaction and retention helpers for
    /// eighty virtual days. Newer timestamps insert at the left edge of each
    /// tool's DESC index range; a small round-trip test never splits that tree.
    #[test]
    fn sustained_metrics_persistence_bounds_growth_and_preserves_retention() {
        const TICKS: i64 = 960;
        const STEP_MICROS: i64 = 2 * 60 * 60 * 1_000_000;
        const START_MICROS: i64 = 1_700_000_000_000_000;
        let dir = tempfile::tempdir().expect("metrics soak directory");
        let db_path = dir.path().join("sustained_metrics.sqlite3");
        let database_url = format!("sqlite:///{}", db_path.display());
        let conn = open_metrics_connection(&database_url).expect("open metrics soak database");
        conn.execute_raw("PRAGMA journal_mode = WAL")
            .expect("match the live mailbox journal mode");
        ensure_metrics_schema(&conn);
        let mut snapshot: Vec<_> = [
            "send_message",
            "fetch_inbox",
            "register_agent",
            "health_check",
            "file_reservation_paths",
            "search_messages",
            "reply_message",
            "acknowledge_message",
        ]
        .into_iter()
        .map(|name| MetricsSnapshotEntry {
            name: name.to_string(),
            calls: 0,
            errors: 0,
            rejections: 0,
            cluster: "regression".to_string(),
            capabilities: vec!["metrics".to_string()],
            complexity: "simple".to_string(),
            latency: None,
        })
        .collect();

        for tick in 0..TICKS {
            for (tool_index, entry) in snapshot.iter_mut().enumerate() {
                entry.calls =
                    u64::try_from((tick + 1) * 10).unwrap() + u64::try_from(tool_index).unwrap();
                entry.errors = u64::try_from(tick / 20).unwrap();
            }
            let collected_ts = START_MICROS + tick * STEP_MICROS;
            persist_snapshot_rows(&conn, collected_ts, &snapshot)
                .unwrap_or_else(|error| panic!("metrics persistence at tick {tick}: {error}"));
            if u64::try_from(tick)
                .unwrap()
                .is_multiple_of(PRUNE_INTERVAL_TICKS)
            {
                prune_old_snapshot_rows(&conn, collected_ts);
            }
            if tick % 120 == 119 {
                let pages = conn.query_sync("PRAGMA page_count", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap();
                let page_size = conn.query_sync("PRAGMA page_size", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap();
                // Fewer than 3,400 retained rows of small metrics need well
                // under 2 MiB, including both indexes and reusable free pages.
                // The 0.4.10 one-cell-leaf defect exceeds this by many times.
                assert!(
                    pages * page_size <= 2 * 1024 * 1024,
                    "metrics page growth at tick {tick}: {pages} pages of {page_size} bytes"
                );
            }
        }

        let latest_ts = START_MICROS + (TICKS - 1) * STEP_MICROS;
        let cutoff = latest_ts - METRICS_RETENTION_DAYS * 86_400_000_000;
        prune_old_snapshot_rows(&conn, latest_ts);
        let retained_ticks = METRICS_RETENTION_DAYS * 86_400_000_000 / STEP_MICROS + 1;
        let expected_rows = retained_ticks * i64::try_from(snapshot.len()).unwrap();
        let totals = conn
            .query_sync(
                "SELECT COUNT(*) AS n, MIN(collected_ts) AS oldest, \
                 MAX(collected_ts) AS newest FROM tool_metrics_snapshots",
                &[],
            )
            .expect("retention totals");
        assert_eq!(totals[0].get_named::<i64>("n").unwrap(), expected_rows);
        assert_eq!(totals[0].get_named::<i64>("oldest").unwrap(), cutoff);
        assert_eq!(totals[0].get_named::<i64>("newest").unwrap(), latest_ts);
        conn.close_sync()
            .expect("close and flush sustained metrics fixture");

        // Public observer paths must recover the same latest sample after the
        // writer closes, including the cumulative counters used by the TUI.
        assert_eq!(
            persisted_metric_store_size(&database_url),
            u64::try_from(expected_rows).unwrap()
        );
        let latest = load_latest_persisted_metrics(&database_url, snapshot.len());
        assert_eq!(latest.len(), snapshot.len());
        for expected in &snapshot {
            let actual = latest
                .iter()
                .find(|metric| metric.tool_name == expected.name)
                .expect("every persisted tool has a latest sample");
            assert_eq!(actual.collected_ts, latest_ts);
            assert_eq!(actual.calls, expected.calls);
            assert_eq!(actual.errors, expected.errors);
        }

        // The engine's own integrity check was green in the report. Use an
        // independent reader as well as explicit growth and content checks.
        let canonical = mcp_agent_mail_db::CanonicalDbConn::open_file(
            db_path.to_str().expect("UTF-8 metrics database path"),
        )
        .expect("open quiescent metrics database with canonical SQLite");
        let integrity = canonical.query_sync("PRAGMA integrity_check", &[]).unwrap();
        assert_eq!(integrity.len(), 1);
        assert_eq!(integrity[0].get_as::<String>(0).unwrap(), "ok");
        let rows = canonical
            .query_sync("SELECT COUNT(*) FROM tool_metrics_snapshots", &[])
            .unwrap();
        assert_eq!(rows[0].get_as::<i64>(0).unwrap(), expected_rows);
    }
}
