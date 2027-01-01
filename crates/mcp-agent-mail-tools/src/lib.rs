//! MCP tools and resources implementation for MCP Agent Mail
//!
//! This crate provides implementations for all 39 MCP tools:
//! - Infrastructure cluster (4 tools)
//! - Identity cluster (6 tools)
//! - Messaging cluster (6 tools)
//! - Contact cluster (4 tools)
//! - File reservation cluster (4 tools)
//! - Search cluster (2 tools)
//! - Workflow macro cluster (4 tools)
//! - Product bus cluster (5 tools)
//! - Build slot cluster (3 tools)
//!
//! And 25 MCP resources for read-only data access.

#![forbid(unsafe_code)]
#![recursion_limit = "256"]
#![allow(
    clippy::needless_pass_by_value,
    clippy::needless_borrows_for_generic_args,
    clippy::too_many_lines,
    clippy::items_after_statements,
    clippy::needless_borrow,
    clippy::manual_ignore_case_cmp
)]

mod archive_read;

#[cfg(test)]
mod issue353_bootstrap_tests {
    use super::tool_util::{
        DB_POOL_BOOTSTRAP_GATE, DB_POOL_BOOTSTRAP_PROMOTIONS, get_db_pool_for_config,
    };
    use mcp_agent_mail_core::Config;
    use mcp_agent_mail_db::DbPoolConfig;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::{Duration, Instant};

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn mailbox() -> (tempfile::TempDir, DbPoolConfig) {
        let scratch = tempfile::tempdir().unwrap();
        let storage_root = scratch.path().join("archive");
        std::fs::create_dir_all(&storage_root).unwrap();
        let config = Config {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                &scratch.path().join("mail.sqlite3"),
            ),
            storage_root,
            ..Default::default()
        };
        let pool = DbPoolConfig {
            database_url: config.database_url,
            storage_root: Some(config.storage_root),
            min_connections: 1,
            max_connections: 4,
            warmup_connections: 0,
            ..Default::default()
        };
        (scratch, pool)
    }

    #[test]
    fn gh353_cold_loser_returns_retryable_busy_before_promotion() {
        let _serial = TEST_LOCK.lock().unwrap();
        let (_scratch, config) = mailbox();
        let initializer = DB_POOL_BOOTSTRAP_GATE.lock().unwrap();
        let before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
        // `WriteDbPool` is not `Debug`, so `unwrap_err()` does not compile.
        let Err(error) = get_db_pool_for_config(&config) else {
            panic!("a losing cold initializer must be refused, not handed a pool");
        };
        let after = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
        drop(initializer);
        assert_eq!(crate::tool_error_code(&error), Some("RESOURCE_BUSY"));
        assert_eq!(before, after, "losing initializer attempted promotion");
    }

    #[test]
    fn gh353_cached_lazy_pool_is_not_admitted_as_warm() {
        if isolated_bootstrap_cancellation() {
            return;
        }
        let (scratch, config) = mailbox();
        let lazy = mcp_agent_mail_db::get_or_create_pool(&config).unwrap();
        assert!(!lazy.is_initialized());
        assert!(mcp_agent_mail_db::get_cached_pool(&config).is_some());
        let _initializer = DB_POOL_BOOTSTRAP_GATE.lock().unwrap();
        let before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
        let Err(error) = get_db_pool_for_config(&config) else {
            panic!("cached construction must not bypass the cold initializer");
        };
        assert_eq!(crate::tool_error_code(&error), Some("RESOURCE_BUSY"));
        assert_eq!(DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed), before);
        assert!(!lazy.is_initialized());
        assert!(!scratch.path().join("mail.sqlite3").exists());
        assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
    }

    #[test]
    fn gh353_cold_checkout_completes_inside_existing_bridge_before_handoff() {
        if isolated_bootstrap_cancellation() {
            return;
        }
        let (scratch, config) = mailbox();
        let lazy = mcp_agent_mail_db::get_or_create_pool(&config).unwrap();
        let storage_root = config.storage_root.as_ref().unwrap();
        let sqlite_path = scratch.path().join("mail.sqlite3");
        let before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
        fastmcp_core::block_on(async {
            let cx = asupersync::Cx::current().expect("real runtime context");
            let ctx = fastmcp::McpContext::new(cx, 1);
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
            let (pool, guard) = super::tool_util::bootstrap_db_pool_with_barrier_handoff(
                &config,
                storage_root,
                Some(&sqlite_path),
                Some(&ctx),
            )
            .expect("first checkout within an already-running synchronous bridge");
            assert!(pool.is_initialized());
            assert!(lazy.is_initialized());
            assert_eq!(pool.engine_identity_key(), lazy.engine_identity_key());
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 1);
            let conn = pool.acquire(ctx.cx()).await.into_result().unwrap();
            conn.query_sync("SELECT 1 FROM projects LIMIT 0", &[])
                .expect("bootstrap returned an initialized schema");
            drop(conn);
            drop(guard);
        });
        assert_eq!(
            DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed) - before,
            1
        );
        assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);

        // Keep the initialized engine alive while proving the true hot path
        // bypasses initializer admission and performs no further checkout.
        let before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
        let _initializer = DB_POOL_BOOTSTRAP_GATE.lock().unwrap();
        let warm = get_db_pool_for_config(&config).expect("initialized cached engine is warm");
        assert!(warm.is_initialized());
        assert_eq!(warm.engine_identity_key(), lazy.engine_identity_key());
        assert_eq!(DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed), before);
    }

    fn write_bootstrap_archive(storage_root: &std::path::Path) {
        let project = storage_root.join("projects").join("bootstrap-recovery");
        let messages = project.join("messages").join("2026").join("10");
        std::fs::create_dir_all(&messages).unwrap();
        std::fs::write(
            project.join("project.json"),
            r#"{"slug":"bootstrap-recovery","human_key":"/bootstrap-recovery"}"#,
        )
        .unwrap();
        for name in ["Alice", "Bob"] {
            let agent = project.join("agents").join(name);
            std::fs::create_dir_all(&agent).unwrap();
            std::fs::write(
                agent.join("profile.json"),
                serde_json::json!({
                    "name": name, "program": "coder", "model": "test",
                    "inception_ts": "2026-10-28T00:00:00Z",
                    "last_active_ts": "2026-10-28T00:00:01Z"
                })
                .to_string(),
            )
            .unwrap();
        }
        std::fs::write(
            messages.join("2026-10-28T12-00-00Z__first__1.md"),
            "---json\n{\"id\":1,\"from\":\"Alice\",\"to\":[\"Bob\"],\"subject\":\"First\",\"importance\":\"normal\",\"ack_required\":false,\"created_ts\":\"2026-10-28T12:00:00Z\",\"attachments\":[]}\n---\n\nfirst body\n",
        )
        .unwrap();
    }

    #[test]
    fn gh353_missing_database_refuses_unprotected_archive_before_writer_handoff() {
        if isolated_bootstrap_cancellation() {
            return;
        }
        let (scratch, config) = mailbox();
        write_bootstrap_archive(config.storage_root.as_ref().unwrap());
        let error = get_db_pool_for_config(&config)
            .map(drop)
            .expect_err("bootstrap must refuse a legacy archive without continuity evidence");
        let data = error.data.expect("structured bootstrap failure");
        let detail = data["error"]["data"]["error_detail"].as_str().unwrap();
        assert!(detail.contains("archive recovery requires explicit state-loss acceptance"));
        assert!(!scratch.path().join("mail.sqlite3").exists());
        assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
    }

    #[test]
    fn gh353_missing_database_recovers_archive_before_writer_handoff() {
        if isolated_bootstrap_cancellation() {
            return;
        }
        let (scratch, config) = mailbox();
        let storage_root = config.storage_root.as_ref().unwrap();
        write_bootstrap_archive(storage_root);
        // Publish the same cursor ceiling and receipt checkpoint as startup
        // from an independent source, leaving the live database absent.
        let seed = scratch.path().join("seed.sqlite3");
        mcp_agent_mail_db::reconstruct_from_archive(&seed, storage_root).unwrap();
        let source = mcp_agent_mail_db::CanonicalDbConn::open_file(seed.to_str().unwrap()).unwrap();
        mcp_agent_mail_db::reconstruct_state::checkpoint_cursor(&source, storage_root).unwrap();
        mcp_agent_mail_db::recovery_state::ensure_checkpoint(&source, storage_root).unwrap();
        drop(source);
        let lazy = mcp_agent_mail_db::get_or_create_pool(&config).unwrap();
        let sqlite_path = scratch.path().join("mail.sqlite3");
        assert!(!sqlite_path.exists());
        assert!(!lazy.is_initialized());

        // The archive reconstruction really acquires the recovery barrier.
        // It cannot succeed if this request is already a counted writer when
        // lazy initialization reaches that nested promotion.
        let request = get_db_pool_for_config(&config)
            .expect("cold tool bootstrap must not drain its own write lease");
        assert!(request.is_initialized());
        assert_eq!(request.engine_identity_key(), lazy.engine_identity_key());
        let cached = mcp_agent_mail_db::get_cached_pool(&config)
            .expect("recovered initializer remains published in the cache");
        assert!(cached.is_initialized());
        assert_eq!(cached.engine_identity_key(), request.engine_identity_key());
        fastmcp_core::block_on(async {
            let cx = asupersync::Cx::current().expect("real runtime context");
            let conn = request.acquire(&cx).await.into_result().unwrap();
            let rows = conn
                .query_sync("SELECT id, subject, body_md FROM messages", &[])
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get_named::<i64>("id").unwrap(), 1);
            assert_eq!(rows[0].get_named::<String>("subject").unwrap(), "First");
            assert!(
                rows[0]
                    .get_named::<String>("body_md")
                    .unwrap()
                    .contains("first body")
            );
        });
        mcp_agent_mail_db::forensics::verify_recovery_receipt_state(storage_root, &sqlite_path)
            .expect("real reconstruction preserved a durable recovery receipt");
        drop(request);
        assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
    }

    #[test]
    fn gh353_hot_requests_bypass_initializer_gate() {
        let _serial = TEST_LOCK.lock().unwrap();
        let (_scratch, config) = mailbox();
        let first = get_db_pool_for_config(&config).unwrap();
        let engine = first.engine_identity_key();
        drop(first);
        let before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
        let _initializer = DB_POOL_BOOTSTRAP_GATE.lock().unwrap();
        for _ in 0..64 {
            let request = get_db_pool_for_config(&config).unwrap();
            assert_eq!(request.engine_identity_key(), engine);
        }
        assert_eq!(DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed), before);
    }

    #[test]
    fn gh353_concurrent_cold_callers_converge_on_one_engine() {
        let _serial = TEST_LOCK.lock().unwrap();
        let (_scratch, config) = mailbox();
        let start = Arc::new(Barrier::new(8));
        let before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
        let identities = std::thread::scope(|scope| {
            let mut tasks = Vec::new();
            for _ in 0..8 {
                let start = Arc::clone(&start);
                let config = config.clone();
                tasks.push(scope.spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(60);
                    start.wait();
                    loop {
                        match get_db_pool_for_config(&config) {
                            Ok(pool) => return pool.engine_identity_key(),
                            Err(error) => {
                                assert_eq!(crate::tool_error_code(&error), Some("RESOURCE_BUSY"));
                                assert!(Instant::now() < deadline, "initializer never completed");
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                    }
                }));
            }
            tasks
                .into_iter()
                .map(std::thread::ScopedJoinHandle::join)
                .collect::<Vec<_>>()
        });
        let identities = identities
            .into_iter()
            .map(Result::unwrap)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(identities.len(), 1);
        assert_eq!(
            DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed) - before,
            1
        );
    }

    #[test]
    fn gh353_factory_admission_contention_stays_retryable() {
        // A maintenance worker cold-building the same mailbox makes the shared
        // pool factory refuse with ResourceBusy after this caller already won
        // the gate. Clients must see retryable contention, as for the gate.
        let busy =
            super::tool_util::pool_bootstrap_error(mcp_agent_mail_db::DbError::ResourceBusy(
                "runtime pool initialization for this mailbox is in progress".into(),
            ));
        assert_eq!(crate::tool_error_code(&busy), Some("RESOURCE_BUSY"));
        let failed = super::tool_util::pool_bootstrap_error(mcp_agent_mail_db::DbError::Sqlite(
            "disk I/O error".into(),
        ));
        assert_eq!(failed.code, fastmcp::McpErrorCode::InternalError);
    }

    fn isolated_bootstrap_cancellation() -> bool {
        let name = std::thread::current()
            .name()
            .expect("named bootstrap test")
            .to_owned();
        if std::env::var("AM_BOOTSTRAP_CANCELLATION_CHILD").as_deref() == Ok(name.as_str()) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env("AM_BOOTSTRAP_CANCELLATION_CHILD", &name)
            .output()
            .expect("run isolated bootstrap cancellation test");
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "isolated test failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    fn assert_cold_bootstrap_cancellation(request_local: bool) {
        if isolated_bootstrap_cancellation() {
            return;
        }
        let (scratch, config) = mailbox();
        let storage_root = config.storage_root.clone().unwrap();
        let sqlite_path = scratch.path().join("mail.sqlite3");
        let request_cx = asupersync::Cx::for_testing();
        let ctx = fastmcp::McpContext::new(request_cx.clone(), 1);
        let request_cancellation = ctx.request_cancellation();
        // Keep real writer ownership alive throughout cancellation. A cold
        // initializer must reopen admission without draining or retiring it.
        let writer = mcp_agent_mail_db::write_barrier::begin_write_activity();
        let before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
        let worker_config = config.clone();
        let worker_path = sqlite_path.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = super::tool_util::bootstrap_db_pool_with_barrier_handoff(
                &worker_config,
                &storage_root,
                Some(&worker_path),
                Some(&ctx),
            )
            .map(drop);
            done_tx.send(result).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let promotion_entered = loop {
            if DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed) > before {
                // A failed try_lock can be ordinary mutex contention. Observe
                // a full bounded wait instead: the probe's second callback
                // sees only the retained writer if admission really parked,
                // or two writers if the probe itself was admitted. Either
                // result releases the probe without changing the held writer.
                let mut checks = 0;
                let parked =
                    mcp_agent_mail_db::write_barrier::begin_write_activity_cancellable_with(|| {
                        checks += 1;
                        if checks == 1 {
                            Ok(())
                        } else {
                            Err(mcp_agent_mail_db::write_barrier::active_writer_count() == 1)
                        }
                    })
                    .is_err_and(|parked| parked);
                if parked {
                    break true;
                }
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        if request_local {
            let _ = request_cancellation.cancel();
        } else {
            request_cx.set_cancel_requested(true);
        }
        let completed = done_rx.recv_timeout(Duration::from_secs(2));
        let writers = mcp_agent_mail_db::write_barrier::active_writer_count();
        let admission_reopened =
            mcp_agent_mail_db::write_barrier::try_begin_write_activity().is_some();
        let initializer_released = DB_POOL_BOOTSTRAP_GATE.try_lock().is_ok();
        let factory_unused =
            !sqlite_path.exists() && mcp_agent_mail_db::get_cached_pool(&config).is_none();
        // Release and reap before assertions, including an uncancellable
        // implementation's failure path, so no worker survives this test.
        drop(writer);
        worker.join().expect("bootstrap worker");
        assert!(promotion_entered, "cold bootstrap never entered its drain");
        let error = completed
            .expect("cancelled bootstrap waited for a live writer")
            .expect_err("cancelled bootstrap admitted a write pool");
        assert_eq!(error.code, fastmcp::McpErrorCode::RequestCancelled);
        assert_eq!(writers, 1, "cancellation changed the live writer's lease");
        assert!(admission_reopened, "cancelled bootstrap stranded admission");
        assert!(
            initializer_released,
            "cancelled bootstrap retained its gate"
        );
        assert!(factory_unused, "cancelled drain reached database bootstrap");
        if request_local {
            assert!(
                !request_cx.is_cancel_requested(),
                "request-local cancellation escaped to the ambient context"
            );
        }
    }

    #[test]
    fn gh353_cold_bootstrap_drain_observes_ambient_cancellation() {
        assert_cold_bootstrap_cancellation(false);
    }

    #[test]
    fn gh353_cold_bootstrap_drain_observes_request_local_cancellation() {
        assert_cold_bootstrap_cancellation(true);
    }
}

pub mod build_slots;
pub mod contacts;
pub mod degraded_intents;
pub mod idempotency;
pub mod identity;
pub mod llm;
pub mod macros;
pub mod messaging;
pub mod metrics;
pub mod products;
pub mod proof_gate;
pub mod reservation_index;
pub mod reservation_parity;
pub mod reservations;
pub mod resources;
pub mod search;
pub mod session_identity;

// Re-export tool handlers for server registration
pub use build_slots::*;
pub use contacts::*;
pub use identity::*;
pub use macros::*;
pub use messaging::*;
pub use metrics::{
    LatencySnapshot, MetricsSnapshotEntry, RECENT_TOOL_CALL_CAPACITY, RecentToolCall,
    RecentToolCallOutcome, recent_call_count, recent_calls_since, record_call, record_call_idx,
    record_error, record_error_idx, record_latency, record_latency_idx, record_recent_call,
    record_rejection, record_rejection_idx, reset_tool_latencies, reset_tool_metrics, slow_tools,
    tool_index, tool_meta, tool_metrics_snapshot, tool_metrics_snapshot_full,
};
pub use products::*;
pub use reservation_parity::*;
pub use reservations::*;
pub use resources::*;
pub use search::*;
pub use tool_util::{mcp_error_is_client_refusal, tool_error_code, tool_error_is_client_refusal};

pub mod tool_util {
    use fastmcp::McpErrorCode;
    use fastmcp::prelude::*;
    use mcp_agent_mail_core::Config;
    use mcp_agent_mail_db::{DbError, DbPool, DbPoolConfig, get_or_create_pool};
    use serde_json::{Map, Value, json};
    use std::collections::{BTreeSet, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, LazyLock, Mutex};

    pub(crate) const MALFORMED_ATTACHMENTS_SENTINEL: &str = "[malformed-attachments-json]";
    pub(crate) const MALFORMED_RECIPIENTS_SENTINEL: &str = "[malformed-recipients-json]";

    #[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
    pub(crate) struct ParsedRecipients {
        #[serde(default)]
        pub(crate) to: Vec<String>,
        #[serde(default)]
        pub(crate) cc: Vec<String>,
        #[serde(default)]
        pub(crate) bcc: Vec<String>,
    }

    fn malformed_attachments_payload() -> Vec<serde_json::Value> {
        vec![json!({
            "name": MALFORMED_ATTACHMENTS_SENTINEL,
            "media_type": null,
            "path": null,
            "bytes": null,
        })]
    }

    fn malformed_recipients_payload() -> serde_json::Value {
        json!({
            "to": [MALFORMED_RECIPIENTS_SENTINEL],
            "cc": [],
            "bcc": [],
        })
    }

    fn is_valid_recipients_payload(value: &serde_json::Value) -> bool {
        let Some(object) = value.as_object() else {
            return false;
        };

        ["to", "cc", "bcc"].iter().all(|key| {
            object.get(*key).is_none_or(|entries| {
                entries
                    .as_array()
                    .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
            })
        })
    }

    pub(crate) fn parse_attachment_metadata_json(input: &str) -> Vec<serde_json::Value> {
        match serde_json::from_str::<Vec<serde_json::Value>>(input) {
            Ok(attachments) => attachments,
            Err(_) if input.trim().is_empty() => Vec::new(),
            Err(_) => malformed_attachments_payload(),
        }
    }

    pub(crate) fn parse_recipients_json_value(input: &str) -> serde_json::Value {
        match serde_json::from_str::<serde_json::Value>(input) {
            Ok(value) if is_valid_recipients_payload(&value) => value,
            Ok(_) | Err(_) if input.trim().is_empty() => json!({}),
            Ok(_) | Err(_) => malformed_recipients_payload(),
        }
    }

    pub(crate) fn parse_recipients_lists(input: &str) -> ParsedRecipients {
        serde_json::from_value(parse_recipients_json_value(input)).unwrap_or_else(|_| {
            ParsedRecipients {
                to: vec![MALFORMED_RECIPIENTS_SENTINEL.to_string()],
                cc: Vec::new(),
                bcc: Vec::new(),
            }
        })
    }

    fn legacy_error_payload(
        error_type: &str,
        message: &str,
        recoverable: bool,
        data: serde_json::Value,
    ) -> serde_json::Value {
        json!({
            "error": {
                "type": error_type,
                "message": message,
                "recoverable": recoverable,
                "data": data,
            }
        })
    }

    #[must_use]
    pub fn legacy_mcp_error(
        code: McpErrorCode,
        error_type: &str,
        message: impl Into<String>,
        recoverable: bool,
        data: serde_json::Value,
    ) -> McpError {
        let message = message.into();
        McpError::with_data(
            code,
            message.clone(),
            legacy_error_payload(error_type, &message, recoverable, data),
        )
    }

    #[must_use]
    pub fn legacy_tool_error(
        error_type: &str,
        message: impl Into<String>,
        recoverable: bool,
        data: serde_json::Value,
    ) -> McpError {
        legacy_mcp_error(
            McpErrorCode::ToolExecutionError,
            error_type,
            message,
            recoverable,
            data,
        )
    }

    /// Extract the legacy error code from a tool [`McpError`].
    ///
    /// Reads `data.error.type` (e.g. `"INVALID_ARGUMENT"`) as built via
    /// [`legacy_tool_error`] / [`legacy_mcp_error`]. Returns `None` for errors
    /// without a legacy payload (framework internals, panics).
    #[must_use]
    pub fn tool_error_code(err: &McpError) -> Option<&str> {
        err.data.as_ref()?.get("error")?.get("type")?.as_str()
    }

    /// Classify a legacy tool error CODE as a pure client-side refusal.
    ///
    /// Refusals are invalid input, a not-found lookup, a policy/contact
    /// refusal, a feature-disabled refusal, an idempotency conflict, a
    /// cursor-window miss, or an auth (token/proof) validation failure — as
    /// opposed to a server fault (DB errors, `RESOURCE_BUSY`, timeouts,
    /// `ARCHIVE_ERROR`, `DISK_FULL`, `DURABILITY_DEGRADED`, internal panics).
    ///
    /// Unknown or unparsable codes classify as server faults, failing toward
    /// visibility (br-315wc).
    #[must_use]
    pub fn tool_error_is_client_refusal(code: &str) -> bool {
        // Availability failures that merely wear an auth-family prefix are
        // server faults, so exclude them before the prefix rules.
        if code == "PROOF_NONCE_STORE_UNAVAILABLE" || code == "SENDER_TOKEN_UNAVAILABLE" {
            return false;
        }
        // Families: input validation and auth/proof validation refusals.
        if code.starts_with("INVALID_") || code.starts_with("EMPTY_") || code.starts_with("PROOF_")
        {
            return true;
        }
        // Not-found lookups (NOT_FOUND, RECIPIENT_NOT_FOUND, AGENT_NOT_FOUND,
        // IDENTITY_NOT_FOUND, ...).
        if code == "NOT_FOUND" || code.ends_with("_NOT_FOUND") {
            return true;
        }
        matches!(
            code,
            // Input validation refusals outside the prefix families.
            "MISSING_FIELD"
                | "MISSING_PANE_ID"
                | "TYPE_ERROR"
                | "TOO_MANY_PATHS"
                | "PATH_TOO_LONG"
                | "PAYLOAD_TOO_LARGE"
                // Policy / contact refusals.
                | "CONTACT_REQUIRED"
                | "CONTACT_BLOCKED"
                | "CONTACTS_ONLY"
                | "CROSS_PROJECT_RECIPIENT"
                // Feature-disabled refusals.
                | "BROADCAST_DISABLED"
                | "FEATURE_DISABLED"
                | "WORKTREES_DISABLED"
                // Advisory conflicts the client is expected to resolve.
                | "FILE_RESERVATION_CONFLICT"
                | "IDEMPOTENCY_KEY_CONFLICT"
                // Cursor-window misses.
                | "CURSOR_EXPIRED"
                | "CURSOR_AHEAD"
                // Auth/token validation failures.
                | "SENDER_TOKEN_REQUIRED"
                | "SENDER_TOKEN_MISMATCH"
        )
    }

    /// Whole-error variant of [`tool_error_is_client_refusal`]: `true` only
    /// when the error carries a legacy code that classifies as a client
    /// refusal. Errors without an extractable code classify as server faults.
    #[must_use]
    pub fn mcp_error_is_client_refusal(err: &McpError) -> bool {
        tool_error_code(err).is_some_and(tool_error_is_client_refusal)
    }

    fn is_retryable_post_commit_visibility_probe(message: &str) -> bool {
        message.contains("not visible after commit")
    }

    fn resource_busy_message(message: &str) -> String {
        if mcp_agent_mail_db::is_mailbox_ownership_contention(message) {
            format!(
                "Resource is temporarily busy: a running Agent Mail server owns this mailbox. \
                 Route this operation through that server (or stop it) instead of writing \
                 directly. Detail: {message}"
            )
        } else {
            "Resource is temporarily busy. Wait a moment and try again.".to_string()
        }
    }

    fn db_error_classification_data(
        classification: mcp_agent_mail_db::DbErrorClassification,
    ) -> serde_json::Value {
        json!({
            "class": classification.class.as_str(),
            "severity": classification.severity.as_str(),
            "repairable": classification.repairable,
            "safe_to_retry": classification.safe_to_retry,
            "safe_to_continue_read_only": classification.safe_to_continue_read_only,
            "blocks_edits": classification.blocks_edits,
            "recommended_command": classification.recommended_command,
        })
    }

    fn db_failure_envelope_data(envelope: &mcp_agent_mail_db::DbFailureEnvelope) -> Value {
        serde_json::to_value(envelope).unwrap_or_else(|err| {
            json!({
                "schema_version": mcp_agent_mail_db::DB_FAILURE_ENVELOPE_SCHEMA_VERSION,
                "serialization_error": err.to_string(),
            })
        })
    }

    fn db_error_data(
        classification: mcp_agent_mail_db::DbErrorClassification,
        failure_envelope: &mcp_agent_mail_db::DbFailureEnvelope,
        extra: Value,
    ) -> Value {
        let mut object = match extra {
            Value::Object(object) => object,
            _ => Map::new(),
        };
        object.insert(
            "db_error_classification".to_string(),
            db_error_classification_data(classification),
        );
        object.insert(
            "failure_envelope".to_string(),
            db_failure_envelope_data(failure_envelope),
        );
        Value::Object(object)
    }

    fn pool_error_message(detail: &str) -> &'static str {
        mcp_agent_mail_db::error::pool_setup_timeout_advice(detail).unwrap_or(
            "Database connection pool exhausted. Reduce concurrency or increase pool settings.",
        )
    }

    /// Build the JSON retry-context block for a spent retry budget (D3).
    fn retry_exhaustion_data(
        operation: &'static str,
        attempts: u32,
        budget: u32,
        elapsed_ms: u64,
    ) -> Value {
        json!({
            "operation": operation,
            "attempts_made": attempts,
            "retry_budget": budget,
            "elapsed_wait_ms": elapsed_ms,
            "budget_exhausted": true,
            "immediate_retry_useful": false,
        })
    }

    #[allow(clippy::too_many_lines)]
    #[must_use]
    pub fn db_error_to_mcp_error(e: DbError) -> McpError {
        let classification = e.classification();
        let failure_envelope = e.failure_envelope();
        // A5 (br-bvq1x.1.5): record the typed class at the single chokepoint
        // where a DB error is surfaced to a caller, so corruption-class trend
        // counters (and the K3 circuit breaker) see every classified failure
        // exactly once. A semantic miss (GH#313) is not a storage failure and
        // must not feed the failure trend.
        if classification.class != mcp_agent_mail_db::DbErrorClass::RequestSemanticError {
            mcp_agent_mail_core::global_metrics()
                .corruption
                .record_class(classification.class.as_str());
        }
        match e {
            // D3 (br-bvq1x.4.3): a bounded retry loop already spent its
            // budget. Render an honest, class-distinct envelope that reports
            // the attempts made and elapsed wait instead of advising another
            // blind retry. Classification delegates to the wrapped error, so
            // `classification.class` is the wrapped error's class.
            DbError::RetryBudgetExhausted {
                operation,
                attempts,
                budget,
                elapsed_ms,
                inner,
            } => {
                let inner_detail = inner.to_string();
                let retry_data = retry_exhaustion_data(operation, attempts, budget, elapsed_ms);
                match classification.class {
                    mcp_agent_mail_db::DbErrorClass::FdExhaustion => {
                        let freed = mcp_agent_mail_db::fd_eviction_freed(&inner_detail);
                        let freed_zero = freed == Some(0);
                        let message = if freed_zero {
                            format!(
                                "File descriptor limit exhausted and repo-cache eviction freed \
                                 nothing after {attempts} attempts. Do NOT retry: close stale \
                                 Agent Mail processes, raise the open-file limit (ulimit -n), \
                                 or restart the owning server, then run `am doctor health`."
                            )
                        } else {
                            format!(
                                "File descriptor limit exhausted ({attempts} attempts over \
                                 {elapsed_ms} ms). Close stale Agent Mail processes or raise \
                                 the open-file limit, then retry once."
                            )
                        };
                        legacy_tool_error(
                            "RESOURCE_BUSY",
                            message,
                            !freed_zero,
                            db_error_data(
                                classification,
                                &failure_envelope,
                                json!({
                                    "error_detail": inner_detail,
                                    "resource_class": "file_descriptors",
                                    "eviction_freed": freed,
                                    "retry_exhaustion": retry_data,
                                }),
                            ),
                        )
                    }
                    mcp_agent_mail_db::DbErrorClass::PoolExhaustion => legacy_tool_error(
                        "DATABASE_POOL_EXHAUSTED",
                        mcp_agent_mail_db::error::pool_setup_timeout_advice(&inner_detail)
                            .map_or_else(
                                || format!(
                                    "Database connection pool exhausted; the server already retried \
                                     {attempts} times over {elapsed_ms} ms. Reduce concurrent agents \
                                     or increase pool settings before retrying."
                                ),
                                |advice| format!(
                                    "Retry budget exhausted after {attempts} attempts over {elapsed_ms} ms. {advice}"
                                ),
                            ),
                        true,
                        db_error_data(
                            classification,
                            &failure_envelope,
                            json!({
                                "error_detail": inner_detail,
                                "retry_exhaustion": retry_data,
                            }),
                        ),
                    ),
                    mcp_agent_mail_db::DbErrorClass::LiveOwnerNoActivityLock => legacy_tool_error(
                        "RESOURCE_BUSY",
                        format!(
                            "Resource is busy: a running Agent Mail server owns this mailbox \
                             and {attempts} direct-write attempts over {elapsed_ms} ms were \
                             refused. Route this operation through that server instead of \
                             retrying direct writes. Detail: {inner_detail}"
                        ),
                        true,
                        db_error_data(
                            classification,
                            &failure_envelope,
                            json!({
                                "error_detail": inner_detail,
                                "retry_exhaustion": retry_data,
                            }),
                        ),
                    ),
                    mcp_agent_mail_db::DbErrorClass::BusyRetryable => legacy_tool_error(
                        "RESOURCE_BUSY",
                        format!(
                            "Resource is temporarily busy and the retry budget is exhausted \
                             ({attempts} attempts over {elapsed_ms} ms). Do not immediately \
                             retry: run `am doctor locks --json` to identify the lock holder, \
                             wait for it to clear, then try once more."
                        ),
                        true,
                        db_error_data(
                            classification,
                            &failure_envelope,
                            json!({
                                "error_detail": inner_detail,
                                "retry_exhaustion": retry_data,
                            }),
                        ),
                    ),
                    // Corruption and config classes are never retried by the
                    // bounded loops; if one ever arrives wrapped, fall back to
                    // the wrapped error's own distinct envelope.
                    _ => db_error_to_mcp_error(*inner),
                }
            }
            DbError::InvalidArgument {
                field: "agent_retired",
                message,
            } => legacy_tool_error(
                "AGENT_RETIRED",
                message.clone(),
                true,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "state": "retired",
                        "error_detail": message,
                    }),
                ),
            ),
            DbError::InvalidArgument {
                field: "agent_deregistered",
                message,
            } => legacy_tool_error(
                "AGENT_DEREGISTERED",
                message.clone(),
                false,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "state": "deregistered",
                        "error_detail": message,
                    }),
                ),
            ),
            DbError::InvalidArgument {
                field: "session_identity_mismatch",
                message,
            } => legacy_tool_error(
                "SESSION_IDENTITY_MISMATCH",
                message.clone(),
                false,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "error_detail": message,
                        "phase": "session_authorization",
                    }),
                ),
            ),
            DbError::InvalidArgument {
                field: field @ ("agent_credential_mismatch" | "agent_credential_unavailable"),
                message,
            } => legacy_tool_error(
                if field == "agent_credential_mismatch" {
                    "SENDER_TOKEN_MISMATCH"
                } else {
                    "SENDER_TOKEN_UNAVAILABLE"
                },
                message.clone(),
                false,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "field": "sender_token",
                        "error_detail": message,
                        "phase": "credential_authorization",
                    }),
                ),
            ),
            DbError::InvalidArgument {
                field:
                    field @ ("cross_project_contact_blocked"
                    | "cross_project_contact_required"
                    | "local_contact_blocked"
                    | "local_contact_required"),
                message,
            } => legacy_tool_error(
                if matches!(
                    field,
                    "cross_project_contact_blocked" | "local_contact_blocked"
                ) {
                    "CONTACT_BLOCKED"
                } else {
                    "CONTACT_REQUIRED"
                },
                message.clone(),
                true,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "field": "to|cc|bcc",
                        "error_detail": message,
                        "phase": "message_admission",
                    }),
                ),
            ),
            // #404: a new link to a product whose row is gone is refused for
            // good. A typed code keeps agents from retrying it like a transient
            // database error.
            DbError::InvalidArgument {
                field: "product_deleted",
                message,
            } => legacy_tool_error(
                "PRODUCT_DELETED",
                message.clone(),
                false,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "entity": "Product",
                        "state": "deleted",
                        "error_detail": message,
                    }),
                ),
            ),
            DbError::InvalidArgument { field, message } => legacy_tool_error(
                "INVALID_ARGUMENT",
                format!(
                    "Invalid argument value: {field}: {message}. Check that all parameters have valid values."
                ),
                true,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "field": field,
                        "error_detail": message,
                    }),
                ),
            ),
            DbError::NotFound { entity, identifier } => legacy_tool_error(
                "NOT_FOUND",
                format!("{entity} not found: {identifier}"),
                true,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "entity": entity,
                        "identifier": identifier,
                    }),
                ),
            ),
            DbError::Duplicate { entity, identifier } => legacy_tool_error(
                "INVALID_ARGUMENT",
                format!("{entity} already exists: {identifier}"),
                true,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "entity": entity,
                        "identifier": identifier,
                    }),
                ),
            ),
            // Nothing but a person can end this state. The text names the file
            // and the cure; it comes first because the path in it may contain
            // words that the classification below looks for.
            DbError::Sqlite(ref message)
            | DbError::Schema(ref message)
            | DbError::Pool(ref message)
            | DbError::Internal(ref message)
                if message.contains(mcp_agent_mail_core::journal_io::LINKED_JOURNAL) =>
            {
                legacy_tool_error(
                    "DATABASE_ERROR",
                    format!("The mailbox cannot be opened: {message}."),
                    false,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({ "error_detail": message }),
                    ),
                )
            }
            DbError::Sqlite(ref message)
            | DbError::Schema(ref message)
            | DbError::Pool(ref message)
            | DbError::Internal(ref message)
                if classification.class
                    == mcp_agent_mail_db::DbErrorClass::WalCertificateCorruption =>
            {
                legacy_tool_error(
                    "DATABASE_ERROR",
                    format!(
                        "WAL certificate validation failed: {message}. {}",
                        mcp_agent_mail_db::error::WAL_CERTIFICATE_RECOVERY_GUIDANCE
                    ),
                    false,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({ "error_detail": message }),
                    ),
                )
            }
            DbError::Sqlite(ref message)
            | DbError::Schema(ref message)
            | DbError::Pool(ref message)
                if e.is_corruption() =>
            {
                let message = message.clone();
                legacy_tool_error(
                    "DATABASE_CORRUPTION",
                    format!(
                        "Database corruption detected: {message}. \
                         Run 'am doctor repair' or 'am doctor reconstruct' to recover."
                    ),
                    false,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({
                            "error_detail": message,
                        }),
                    ),
                )
            }
            // GH#333: keyed on the classification, not the text, so an open
            // that failed at the descriptor ceiling as "busy" is reported as
            // the descriptor exhaustion it is.
            DbError::Sqlite(ref message)
            | DbError::Schema(ref message)
            | DbError::Pool(ref message)
            | DbError::Internal(ref message)
            | DbError::ResourceBusy(ref message)
                if classification.class == mcp_agent_mail_db::DbErrorClass::FdExhaustion =>
            {
                let message = message.clone();
                // D3 (br-bvq1x.4.3): when the failing path reported that
                // repo-cache eviction freed nothing, another retry will
                // deterministically fail — stop advising it.
                let freed = mcp_agent_mail_db::fd_eviction_freed(&message);
                let freed_zero = freed == Some(0);
                let (display, action) = if freed_zero {
                    (
                        "File descriptor limit exhausted and repo-cache eviction freed nothing. \
                         Do NOT retry: close stale Agent Mail processes, raise the open-file \
                         limit (ulimit -n), or restart the owning server, then run \
                         `am doctor health`.",
                        "do not retry; close stale Agent Mail processes, raise the open-file \
                         limit, or restart the owning server",
                    )
                } else {
                    (
                        "File descriptor limit exhausted. Close stale Agent Mail processes or raise the open-file limit, then retry.",
                        "close stale Agent Mail processes or raise the open-file limit, then retry",
                    )
                };
                legacy_tool_error(
                    "RESOURCE_BUSY",
                    display,
                    !freed_zero,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({
                            "error_detail": message,
                            "resource_class": "file_descriptors",
                            "eviction_freed": freed,
                            "recommended_action": action,
                        }),
                    ),
                )
            }
            DbError::Sqlite(ref message)
            | DbError::Schema(ref message)
            | DbError::Pool(ref message)
                if mcp_agent_mail_db::is_lock_error(message) =>
            {
                let message = message.clone();
                // #139: mailbox ownership contention (a long-running
                // `am serve-http` daemon holds the activity lock and a direct
                // mutation was refused) is still RESOURCE_BUSY, but the actionable
                // hint differs from a transient SQLITE_BUSY: the caller should route
                // the write through the running server rather than blindly retrying
                // a direct write that will keep losing the ownership race.
                legacy_tool_error(
                    "RESOURCE_BUSY",
                    resource_busy_message(&message),
                    true,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({
                            "error_detail": message,
                        }),
                    ),
                )
            }
            // A checkout can fail before a connection is admitted, e.g. when
            // recovery state prevents opening a live read-only handle. Keep the
            // public retry advice consistent with the database classification.
            DbError::Pool(message)
                if classification.class
                    == mcp_agent_mail_db::DbErrorClass::ConnectionOrConfigError =>
            {
                legacy_tool_error(
                    "DATABASE_ERROR",
                    format!(
                        "Database connection setup failed. Run `{}` before retrying.",
                        classification.recommended_command
                    ),
                    classification.safe_to_retry,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({ "error_detail": message }),
                    ),
                )
            }
            DbError::Pool(message) => legacy_tool_error(
                "DATABASE_POOL_EXHAUSTED",
                pool_error_message(&message),
                true,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "error_detail": message,
                    }),
                ),
            ),
            DbError::Sqlite(message) | DbError::Schema(message) => {
                // Query helpers preserve the driver text in Sqlite/Schema
                // errors. Keep its already-known pool classification in the
                // wire code; do not change the classifier or retry policy.
                // Earlier corruption/FD/lock cases retain their precedence.
                let (error_type, display) =
                    if classification.class == mcp_agent_mail_db::DbErrorClass::PoolExhaustion {
                        ("DATABASE_POOL_EXHAUSTED", pool_error_message(&message))
                    } else {
                        (
                            "DATABASE_ERROR",
                            "A database error occurred. This may be a transient issue - try again.",
                        )
                    };
                legacy_tool_error(
                    error_type,
                    display,
                    true,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({
                            "error_detail": message,
                        }),
                    ),
                )
            }
            DbError::Serialization(message) => {
                // Python-parity hint selection based on error content
                let hint = if message.contains("got an unexpected keyword argument") {
                    " Check parameter names for typos."
                } else if message.contains("missing") && message.contains("required") {
                    " Ensure all required parameters are provided."
                } else if message.contains("NoneType") {
                    " A required value was None/null."
                } else {
                    ""
                };
                legacy_tool_error(
                    "TYPE_ERROR",
                    format!("Argument type mismatch: {message}.{hint}"),
                    true,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({ "error_detail": message }),
                    ),
                )
            }
            DbError::Internal(message) if is_retryable_post_commit_visibility_probe(&message) => {
                legacy_tool_error(
                    "RESOURCE_BUSY",
                    "Resource is temporarily busy. Wait a moment and try again.",
                    true,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({
                            "error_detail": message,
                        }),
                    ),
                )
            }
            DbError::Internal(message) => legacy_tool_error(
                "UNHANDLED_EXCEPTION",
                format!("Unexpected error (DbError): {message}"),
                false,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "error_detail": message,
                    }),
                ),
            ),
            DbError::PoolExhausted {
                message,
                pool_size,
                max_overflow,
            } => legacy_tool_error(
                "DATABASE_POOL_EXHAUSTED",
                pool_error_message(&message),
                true,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "error_detail": message,
                        "pool_size": pool_size,
                        "max_overflow": max_overflow,
                    }),
                ),
            ),
            DbError::ResourceBusy(message) => legacy_tool_error(
                "RESOURCE_BUSY",
                resource_busy_message(&message),
                true,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "error_detail": message,
                    }),
                ),
            ),
            DbError::CircuitBreakerOpen {
                message,
                failures,
                reset_after_secs,
            } => legacy_tool_error(
                "RESOURCE_BUSY",
                format!(
                    "Circuit breaker open: {message}. Database experiencing sustained failures. \
                     Wait {reset_after_secs:.0}s before retrying."
                ),
                true,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "error_detail": message,
                        "failures": failures,
                        "reset_after_secs": reset_after_secs,
                    }),
                ),
            ),
            DbError::IntegrityCorruption { message, details }
                if classification.class
                    == mcp_agent_mail_db::DbErrorClass::WalCertificateCorruption =>
            {
                legacy_tool_error(
                    "DATABASE_ERROR",
                    format!(
                        "WAL certificate validation failed: {message}. {}",
                        mcp_agent_mail_db::error::WAL_CERTIFICATE_RECOVERY_GUIDANCE
                    ),
                    false,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({
                            "error_detail": message,
                            "corruption_details": details,
                        }),
                    ),
                )
            }
            DbError::IntegrityCorruption { message, details }
                if classification.class == mcp_agent_mail_db::DbErrorClass::FtsIndexCorruption =>
            {
                legacy_tool_error(
                    "DATABASE_ERROR",
                    format!(
                        "Search index corruption detected: {message}. \
                         Run 'am doctor fix --list --json' to inspect repair options."
                    ),
                    true,
                    db_error_data(
                        classification,
                        &failure_envelope,
                        json!({
                            "error_detail": message,
                            "corruption_details": details,
                        }),
                    ),
                )
            }
            DbError::IntegrityCorruption { message, details } => legacy_tool_error(
                "DATABASE_CORRUPTION",
                format!(
                    "Database integrity check failed: {message}. \
                     The database may be corrupted; consider restoring from backup."
                ),
                false,
                db_error_data(
                    classification,
                    &failure_envelope,
                    json!({
                        "error_detail": message,
                        "corruption_details": details,
                    }),
                ),
            ),
        }
    }

    pub fn db_outcome_to_mcp_result<T>(out: Outcome<T, DbError>) -> McpResult<T> {
        match out {
            Outcome::Ok(v) => Ok(v),
            Outcome::Err(e) => Err(db_error_to_mcp_error(e)),
            Outcome::Cancelled(_) => Err(McpError::request_cancelled()),
            Outcome::Panicked(p) => Err(McpError::internal_error(format!(
                "Internal panic: {}",
                p.message()
            ))),
        }
    }

    /// Live database lease for mutation paths. The guard brackets pool
    /// bootstrap and the caller's entire operation, invalidating archive-read
    /// decisions on both entry and exit.
    pub struct WriteDbPool {
        pool: DbPool,
        _guard: crate::archive_read::WriteGuard,
    }

    impl std::ops::Deref for WriteDbPool {
        type Target = DbPool;

        fn deref(&self) -> &Self::Target {
            &self.pool
        }
    }

    // Only one genuinely cold caller may enter pool initialization. A loser
    // must not queue another recovery-style promotion behind the winner: that
    // was the GH#353 path that repeatedly closed maintenance write admission.
    // Hot callers never touch this gate because get_db_pool_for_config returns
    // from the cache before entering this helper.
    pub(super) static DB_POOL_BOOTSTRAP_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    #[cfg(test)]
    pub(super) static DB_POOL_BOOTSTRAP_PROMOTIONS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// A maintenance worker cold-building the same mailbox makes the pool
    /// factory refuse with `ResourceBusy`. That is the same retryable
    /// contention as losing the initializer gate, not an internal failure.
    pub(super) fn pool_bootstrap_error(error: DbError) -> McpError {
        match error {
            DbError::ResourceBusy(_) => db_error_to_mcp_error(error),
            error => McpError::internal_error(error.to_string()),
        }
    }

    /// Poll only the first database checkout on its promotion-owning thread.
    /// Tool handlers may already be inside a FastMCP synchronous bridge, so
    /// entering `block_on` or `poll_on_cx` here would panic on nested entry.
    /// The real FrankenSQLite factory, ping, and close run inline; a pool
    /// capacity wait observes notifications and time on each pending poll.
    /// This does not run children or replace the caller's runtime.
    ///
    /// Cancellation is checked between polls and after completion. An
    /// individual synchronous engine/recovery poll must enforce its own
    /// bounds; this bridge cannot interrupt it midway through a durable write.
    /// Background cleanup shares this bridge so shutdown can interrupt a
    /// pending first checkout without moving its thread-owned promotion lease.
    ///
    /// # Errors
    /// Returns the caller's liveness error, or its timeout error when pending
    /// checkout work exhausts the supplied budget.
    #[doc(hidden)]
    pub fn poll_bootstrap_checkout<T, E>(
        timeout: std::time::Duration,
        mut check_live: impl FnMut() -> Result<(), E>,
        timeout_error: impl FnOnce() -> E,
        future: impl std::future::Future<Output = T>,
    ) -> Result<T, E> {
        use std::sync::Arc;
        use std::task::{Context, Poll, Wake, Waker};

        struct CheckoutWake(std::thread::Thread);

        impl Wake for CheckoutWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }

        let waker = Waker::from(Arc::new(CheckoutWake(std::thread::current())));
        let mut task_cx = Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        let started = std::time::Instant::now();
        loop {
            check_live()?;
            if let Poll::Ready(output) = future.as_mut().poll(&mut task_cx) {
                check_live()?;
                return Ok(output);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(timeout_error());
            }
            std::thread::park_timeout(remaining.min(std::time::Duration::from_millis(1)));
        }
    }

    #[cfg(test)]
    mod bootstrap_checkout_poll_tests {
        use super::poll_bootstrap_checkout;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex, mpsc};
        use std::task::{Poll, Waker};
        use std::time::Duration;

        struct CheckoutDrop(Arc<AtomicUsize>);

        impl Drop for CheckoutDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }

        #[test]
        fn ready_checkout_completes_with_zero_pending_budget() {
            let result = poll_bootstrap_checkout(
                Duration::ZERO,
                || Ok::<_, &str>(()),
                || "timeout",
                std::future::ready(42),
            );
            assert_eq!(result, Ok(42));
        }

        #[test]
        fn cancellation_before_first_poll_drops_unstarted_checkout() {
            let drops = Arc::new(AtomicUsize::new(0));
            let owned = CheckoutDrop(Arc::clone(&drops));
            let future = std::future::poll_fn(move |_| -> Poll<()> {
                let _held = &owned;
                panic!("cancelled checkout must not start its factory");
            });
            let result = poll_bootstrap_checkout(
                Duration::from_secs(1),
                || Err("cancelled"),
                || "timeout",
                future,
            );
            assert_eq!(result, Err("cancelled"));
            assert_eq!(drops.load(Ordering::Acquire), 1);
        }

        #[test]
        fn cancellation_while_pending_drops_checkout() {
            let drops = Arc::new(AtomicUsize::new(0));
            let owned = CheckoutDrop(Arc::clone(&drops));
            let cancelled = AtomicBool::new(false);
            let signal = &cancelled;
            let future = std::future::poll_fn(move |_| {
                let _held = &owned;
                signal.store(true, Ordering::Release);
                Poll::<()>::Pending
            });
            let result = poll_bootstrap_checkout(
                Duration::from_secs(1),
                || {
                    if cancelled.load(Ordering::Acquire) {
                        Err("cancelled")
                    } else {
                        Ok(())
                    }
                },
                || "timeout",
                future,
            );
            assert_eq!(result, Err("cancelled"));
            assert_eq!(drops.load(Ordering::Acquire), 1);
        }

        #[test]
        fn completed_checkout_is_dropped_when_liveness_changes_during_poll() {
            let drops = Arc::new(AtomicUsize::new(0));
            let mut owned = Some(CheckoutDrop(Arc::clone(&drops)));
            let cancelled = AtomicBool::new(false);
            let signal = &cancelled;
            let future = std::future::poll_fn(move |_| {
                signal.store(true, Ordering::Release);
                Poll::Ready(owned.take().unwrap())
            });
            let result = poll_bootstrap_checkout(
                Duration::from_secs(1),
                || {
                    if cancelled.load(Ordering::Acquire) {
                        Err("cancelled")
                    } else {
                        Ok(())
                    }
                },
                || "timeout",
                future,
            );
            assert!(matches!(result, Err("cancelled")));
            assert_eq!(drops.load(Ordering::Acquire), 1);
        }

        #[test]
        fn pending_timeout_and_unwind_release_checkout_ownership() {
            for panic in [false, true] {
                let drops = Arc::new(AtomicUsize::new(0));
                let owned = CheckoutDrop(Arc::clone(&drops));
                let future = std::future::poll_fn(move |_| {
                    let _held = &owned;
                    assert!(!panic, "checkout panic");
                    Poll::<()>::Pending
                });
                let result = std::panic::catch_unwind(|| {
                    poll_bootstrap_checkout(
                        Duration::ZERO,
                        || Ok::<_, &str>(()),
                        || "timeout",
                        future,
                    )
                });
                if panic {
                    assert!(result.is_err());
                } else {
                    assert_eq!(result.unwrap(), Err("timeout"));
                }
                assert_eq!(drops.load(Ordering::Acquire), 1);
            }
        }

        #[test]
        fn pending_checkout_observes_a_cross_thread_wake() {
            let ready = Arc::new(AtomicBool::new(false));
            let wake = Arc::new(Mutex::new(None::<Waker>));
            let (polled_tx, polled_rx) = mpsc::channel();
            let worker_ready = Arc::clone(&ready);
            let worker_wake = Arc::clone(&wake);
            let worker = std::thread::spawn(move || {
                if polled_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                    worker_ready.store(true, Ordering::Release);
                    worker_wake.lock().unwrap().take().unwrap().wake();
                }
            });
            let mut polled_tx = Some(polled_tx);
            let future = std::future::poll_fn(move |cx| {
                if ready.load(Ordering::Acquire) {
                    return Poll::Ready(42);
                }
                *wake.lock().unwrap() = Some(cx.waker().clone());
                if let Some(tx) = polled_tx.take() {
                    tx.send(()).unwrap();
                }
                Poll::Pending
            });
            let result = poll_bootstrap_checkout(
                Duration::from_secs(5),
                || Ok::<_, &str>(()),
                || "timeout",
                future,
            );
            worker.join().unwrap();
            assert_eq!(result, Ok(42));
        }
    }

    fn initialize_pool_for_handoff(
        pool: &DbPool,
        cfg: &DbPoolConfig,
        ctx: Option<&McpContext>,
    ) -> McpResult<()> {
        if pool.is_initialized() {
            return Ok(());
        }
        // Requests retain their exact cancellation and driver capabilities.
        // Legacy synchronous callers borrow an ambient context when present;
        // a bare worker uses the same runtime-backed context entry as other
        // synchronous server workers, never a test-only context constructor.
        let cx = ctx
            .map(|ctx| ctx.cx().clone())
            .or_else(Cx::current)
            .unwrap_or_else(|| {
                fastmcp_core::block_on(async {
                    Cx::current().expect("Runtime::block_on installs an ambient context")
                })
            });
        let _current = Cx::set_current(Some(cx.clone()));
        let outcome = poll_bootstrap_checkout(
            std::time::Duration::from_millis(cfg.acquire_timeout_ms),
            || {
                ctx.map_or_else(
                    || cx.checkpoint().map_err(|_| McpError::request_cancelled()),
                    ensure_request_live,
                )
            },
            || {
                db_error_to_mcp_error(DbError::ResourceBusy(
                    "database pool initialization checkout timed out; retry the operation".into(),
                ))
            },
            pool.acquire(&cx),
        )?;
        match outcome {
            Outcome::Ok(conn) => {
                drop(conn);
                Ok(())
            }
            Outcome::Err(error) => Err(db_error_to_mcp_error(DbError::Sqlite(error.to_string()))),
            Outcome::Cancelled(_) => Err(McpError::request_cancelled()),
            Outcome::Panicked(payload) => Err(McpError::internal_error(format!(
                "database pool initialization panicked: {}",
                payload.message()
            ))),
        }
    }

    pub(super) fn bootstrap_db_pool_with_barrier_handoff(
        cfg: &DbPoolConfig,
        storage_root: &Path,
        sqlite_path: Option<&Path>,
        ctx: Option<&McpContext>,
    ) -> McpResult<(DbPool, crate::archive_read::WriteGuard)> {
        check_write_pool_cancellation(ctx)?;
        let _initializer = match DB_POOL_BOOTSTRAP_GATE.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(db_error_to_mcp_error(DbError::ResourceBusy(
                    "database pool initialization is already in progress; retry the operation"
                        .into(),
                )));
            }
        };

        // Another caller may have published a pool after our initial cache
        // miss but before we acquired initializer ownership. Recheck while
        // counted as an ordinary writer; if it is now hot, return it without
        // ever closing admission behind the recovery-promotion barrier.
        let guard = begin_pool_write_guard(ctx, storage_root, sqlite_path)?;
        if let Some(pool) = mcp_agent_mail_db::get_cached_pool(cfg).filter(DbPool::is_initialized) {
            check_write_pool_cancellation(ctx)?;
            return Ok((pool, guard));
        }
        drop(guard);
        check_write_pool_cancellation(ctx)?;

        #[cfg(test)]
        DB_POOL_BOOTSTRAP_PROMOTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let timeout = mcp_agent_mail_db::write_barrier::writer_drain_timeout();
        let (barrier, outcome) = match ctx {
            Some(ctx) => mcp_agent_mail_db::write_barrier::acquire_promotion_barrier_draining_cancellable_with(
                timeout,
                || ensure_request_live(ctx),
            )?,
            None => mcp_agent_mail_db::write_barrier::acquire_promotion_barrier_draining(timeout),
        };
        if let mcp_agent_mail_db::write_barrier::DrainOutcome::TimedOut { remaining_writers } =
            outcome
        {
            drop(barrier);
            return Err(McpError::internal_error(format!(
                "database pool bootstrap deferred because {remaining_writers} writer(s) did not drain before the recovery barrier timeout"
            )));
        }
        check_write_pool_cancellation(ctx)?;
        let pool = get_or_create_pool(cfg).map_err(pool_bootstrap_error)?;
        // Pool construction/cache publication is lazy. Its first checkout can
        // reconstruct a missing or damaged mailbox and acquire this same
        // promotion barrier. Complete that work before counting this request
        // as a writer, or recovery waits for the very request doing the init.
        initialize_pool_for_handoff(&pool, cfg, ctx)?;
        check_write_pool_cancellation(ctx)?;
        // Atomic handoff: register the caller as a writer while the promotion
        // barrier is still closed, then release the barrier. No promotion can
        // enter between cold bootstrap/recovery and the operation using this
        // pool.
        let guard = begin_pool_write_guard(ctx, storage_root, sqlite_path)?;
        drop(barrier);
        Ok((pool, guard))
    }

    pub fn get_db_pool() -> McpResult<WriteDbPool> {
        get_db_pool_for_config(&DbPoolConfig::from_env())
    }

    /// Admit a request without retaining a cancelled waiter behind recovery.
    ///
    /// Both the hot write lease and cold bootstrap drain observe the request's
    /// own cancellation token without cancelling a shared ambient context.
    pub fn get_db_pool_for_request(ctx: &McpContext) -> McpResult<WriteDbPool> {
        get_db_pool_with_admission(&DbPoolConfig::from_env(), Some(ctx))
    }

    pub(crate) fn ensure_request_live(ctx: &McpContext) -> McpResult<()> {
        ctx.ensure_live()
            .map_err(|_| McpError::request_cancelled())?;
        ctx.cx()
            .checkpoint()
            .map_err(|_| McpError::request_cancelled())?;
        Ok(())
    }

    fn check_write_pool_cancellation(ctx: Option<&McpContext>) -> McpResult<()> {
        ctx.map_or(Ok(()), ensure_request_live)
    }

    fn begin_pool_write_guard(
        ctx: Option<&McpContext>,
        storage_root: &Path,
        sqlite_path: Option<&Path>,
    ) -> McpResult<crate::archive_read::WriteGuard> {
        let activity = match ctx {
            Some(ctx) => {
                mcp_agent_mail_db::write_barrier::begin_write_activity_cancellable_with(|| {
                    ensure_request_live(ctx)
                })?
            }
            None => mcp_agent_mail_db::write_barrier::begin_write_activity(),
        };
        let guard =
            crate::archive_read::WriteGuard::from_activity(storage_root, sqlite_path, activity);
        check_write_pool_cancellation(ctx)?;
        Ok(guard)
    }

    pub(crate) fn get_db_pool_for_config(cfg: &DbPoolConfig) -> McpResult<WriteDbPool> {
        get_db_pool_with_admission(cfg, None)
    }

    fn get_db_pool_with_admission(
        cfg: &DbPoolConfig,
        ctx: Option<&McpContext>,
    ) -> McpResult<WriteDbPool> {
        check_write_pool_cancellation(ctx)?;
        let sqlite_path =
            if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&cfg.database_url) {
                None
            } else {
                Some(
                    mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&cfg.database_url)
                        .map_err(|error| McpError::internal_error(error.to_string()))?
                        .canonical_path,
                )
            };
        let storage_root = cfg
            .storage_root
            .clone()
            .unwrap_or_else(|| Config::from_env().storage_root);
        let guard =
            begin_pool_write_guard(ctx, &storage_root, sqlite_path.as_deref().map(Path::new))?;
        if let Some(pool) = mcp_agent_mail_db::get_cached_pool(cfg).filter(DbPool::is_initialized) {
            check_write_pool_cancellation(ctx)?;
            return Ok(WriteDbPool {
                pool,
                _guard: guard,
            });
        }
        // A cold pool may migrate or recover, which requires the promotion
        // barrier. Relinquish this provisional writer first, then perform an
        // explicit barrier-to-writer handoff in the helper.
        drop(guard);
        let (pool, guard) = bootstrap_db_pool_with_barrier_handoff(
            cfg,
            &storage_root,
            sqlite_path.as_deref().map(Path::new),
            ctx,
        )?;
        Ok(WriteDbPool {
            pool,
            _guard: guard,
        })
    }

    /// Session-state key that marks a context made by [`operator_context`].
    /// Only in-process callers can set session state; an MCP client cannot.
    const OPERATOR_ON_BEHALF_STATE_KEY: &str = "mcp_agent_mail.operator_on_behalf";

    /// A context for the operator console to run a tool on an agent's behalf,
    /// such as releasing its reservation or acknowledging its mail.
    ///
    /// The tool behaves as usual except that the agent is not marked active.
    /// GH#334's `last_active_ts` records what the agent itself did; an
    /// operator clearing a dead agent's lock must not make it look alive,
    /// which would also make `force_release_file_reservation` refuse its
    /// other locks.
    #[must_use]
    pub fn operator_context(cx: Cx) -> McpContext {
        let state = fastmcp_core::SessionState::new();
        state.set(OPERATOR_ON_BEHALF_STATE_KEY, true);
        McpContext::with_state(cx, 1, state)
    }

    fn acts_for_operator(ctx: &McpContext) -> bool {
        ctx.get_state::<bool>(OPERATOR_ON_BEHALF_STATE_KEY)
            .unwrap_or(false)
    }

    pub(super) fn reservation_actor(
        ctx: &McpContext,
        agent_id: i64,
    ) -> mcp_agent_mail_db::queries::ReservationActor {
        use mcp_agent_mail_db::queries::ReservationActor;
        if acts_for_operator(ctx) {
            ReservationActor::OperatorFor(agent_id)
        } else {
            ReservationActor::Holder(agent_id)
        }
    }

    /// GH#334: record that the acting agent (the caller, never a recipient)
    /// was active, on the write `pool` the tool already holds. A call made
    /// through [`operator_context`] is the operator's, not the agent's.
    ///
    /// Best-effort: `queries::touch_agent` writes at most once a minute per
    /// agent, and a failed touch is logged, never surfaced to the caller.
    pub async fn touch_acting_agent(ctx: &McpContext, pool: &DbPool, agent_id: Option<i64>) {
        let Some(agent_id) = agent_id.filter(|id| *id > 0) else {
            return;
        };
        if acts_for_operator(ctx) {
            return;
        }
        match mcp_agent_mail_db::queries::touch_agent(ctx.cx(), pool, agent_id).await {
            asupersync::Outcome::Ok(_) => {}
            asupersync::Outcome::Err(error) => {
                tracing::debug!(agent_id, error = %error, "agent activity touch failed");
            }
            asupersync::Outcome::Cancelled(_) | asupersync::Outcome::Panicked(_) => {
                tracing::debug!(agent_id, "agent activity touch did not complete");
            }
        }
    }

    /// [`touch_acting_agent`] for a tool that reads through a live query-only
    /// pool. Optional bookkeeping uses only a hot authoritative pool and
    /// immediate write admission. A completed read must not start recovery or
    /// wait behind it to update a best-effort activity timestamp.
    ///
    /// A read inside the touch interval is remembered without a write, as
    /// `touch_agent` remembers one (br-j08cq).
    pub(crate) async fn touch_acting_agent_after_live_read(
        ctx: &McpContext,
        read_pool: &DbPool,
        agent_id: Option<i64>,
    ) {
        let Some(agent_id) = agent_id.filter(|id| *id > 0) else {
            return;
        };
        if acts_for_operator(ctx) || ensure_request_live(ctx).is_err() {
            return;
        }
        if !mcp_agent_mail_db::queries::agent_touch_due(read_pool, agent_id) {
            mcp_agent_mail_db::queries::note_agent_call(read_pool, agent_id);
            return;
        }
        let Some(activity) = mcp_agent_mail_db::write_barrier::try_begin_write_activity() else {
            return;
        };
        // Count the writer before looking up authority, so a promotion cannot
        // retire the cached pool between lookup and use. A miss neither
        // bootstraps a writer nor consumes the agent's activity throttle.
        let cfg = DbPoolConfig::from_env();
        let Some(pool) = mcp_agent_mail_db::get_cached_pool(&cfg).filter(DbPool::is_initialized)
        else {
            return;
        };
        // The completed read may predate recovery. Numeric agent IDs from a
        // retired generation cannot identify an agent in its replacement.
        // Check while counted so no promotion can retire this generation
        // between validation and the optional write.
        if read_pool.is_closed() || pool.sqlite_path() != read_pool.sqlite_path() {
            return;
        }
        let storage_root = cfg
            .storage_root
            .unwrap_or_else(|| Config::from_env().storage_root);
        let sqlite_path = (pool.sqlite_path() != ":memory:").then(|| Path::new(pool.sqlite_path()));
        let _guard =
            crate::archive_read::WriteGuard::from_activity(&storage_root, sqlite_path, activity);
        if ensure_request_live(ctx).is_ok() {
            touch_acting_agent(ctx, &pool, Some(agent_id)).await;
        }
    }

    /// Tools and resources must agree on the pool key. Each live reader retains
    /// an engine worker and its own working set even after a burst subsides.
    /// Use the same lazy four-reader limit as TUI search (GH#417). Explicit
    /// sizing and the shared in-memory writer keep their configured shape.
    pub(crate) fn live_read_pool_config(config: &Config) -> DbPoolConfig {
        let mut cfg = DbPoolConfig::from_config(config);
        if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&cfg.database_url) {
            return cfg;
        }
        if config.database_pool_size.is_none() && config.database_max_overflow.is_none() {
            cfg.min_connections = 0;
            cfg.max_connections = 4;
        }
        cfg.run_migrations = false;
        cfg.warmup_connections = 0;
        cfg
    }

    /// Open the live mailbox for a read surface without migrations, recovery,
    /// reconciliation, directory creation, or writer-generation changes.
    pub(crate) fn get_live_read_db_pool() -> McpResult<DbPool> {
        let cfg = live_read_pool_config(&Config::from_env());
        if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&cfg.database_url) {
            return get_or_create_pool(&cfg)
                .map_err(|error| McpError::internal_error(error.to_string()));
        }
        // Shared, not per call: a per-call pool opened and closed one engine
        // connection per read, leaking a descriptor wherever the engine
        // cannot reuse it (GH#333, br-8r6dl).
        mcp_agent_mail_db::get_or_create_live_query_only_pool(&cfg)
            .map_err(|error| McpError::internal_error(error.to_string()))
    }

    /// Open the live mailbox through the query-only lane used by request-path
    /// reads that must not wait for archive reconciliation or the write-behind
    /// coalescer.  The caller receives only an existing SQLite connection:
    /// this path never starts migrations, recovery, reconciliation, or a
    /// writer-generation transition.
    pub(crate) fn get_coalescer_bypass_read_db_pool() -> McpResult<DbPool> {
        get_live_read_db_pool()
    }

    /// Reuse a hot authoritative live pool for health reads without advancing
    /// the writer generation. An initialized mailbox whose pool has merely
    /// been dropped (the pool cache holds weak references) opens through the
    /// zero-footprint query-only path: no migrations, recovery, warmup,
    /// sqlite-family writes, or writer-generation changes (br-lg5dd). Only a
    /// genuinely cold bootstrap — missing/empty sqlite file, or a memory
    /// database with no live pool — remains bracketed because it may
    /// initialize, migrate, or recover the mailbox.
    pub(crate) fn get_authoritative_live_db_pool() -> McpResult<DbPool> {
        let cfg = DbPoolConfig::from_env();
        if let Some(pool) = mcp_agent_mail_db::get_cached_pool(&cfg).filter(DbPool::is_initialized)
        {
            return Ok(pool);
        }
        let sqlite_path =
            if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&cfg.database_url) {
                None
            } else {
                Some(
                    mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&cfg.database_url)
                        .map_err(|error| McpError::internal_error(error.to_string()))?
                        .canonical_path,
                )
            };
        let mailbox_initialized = sqlite_path
            .as_deref()
            .is_some_and(|path| std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0));
        if mailbox_initialized {
            return get_live_read_db_pool();
        }
        let storage_root = cfg
            .storage_root
            .clone()
            .unwrap_or_else(|| Config::from_env().storage_root);
        let (pool, guard) = bootstrap_db_pool_with_barrier_handoff(
            &cfg,
            &storage_root,
            sqlite_path.as_deref().map(Path::new),
            None,
        )?;
        drop(guard);
        Ok(pool)
    }

    fn read_pool_setup_error_to_mcp_error(message: String) -> McpError {
        let db_error = if mcp_agent_mail_db::is_lock_error(&message) {
            DbError::ResourceBusy(message)
        } else {
            DbError::Sqlite(message)
        };
        db_error_to_mcp_error(db_error)
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct ReadReconcileInventory {
        projects: usize,
        agents: usize,
        messages: usize,
        max_message_id: i64,
        project_identities: BTreeSet<mcp_agent_mail_db::MailboxProjectIdentity>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum ReadArchiveSignatureState {
        /// Persisted cross-process epoch protocol (GH#235): O(1) in the
        /// archive tree size. Any mutation window — in this process or any
        /// other — rewrites the on-disk token, changing the stamp.
        Epoch(mcp_agent_mail_storage::ArchiveEpochReadStamp),
        /// Legacy gate for archives without an epoch token (mixed versions):
        /// `HEAD` with a fully clean `projects/` tree, established by a full
        /// `statuses()` walk.
        CleanCommit { head: git2::Oid },
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ReadArchiveSignature {
        storage_root: PathBuf,
        state: ReadArchiveSignatureState,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ReadArchiveInventoryCacheEntry {
        signature: ReadArchiveSignature,
        inventory: mcp_agent_mail_db::ArchiveMessageInventory,
    }

    const READ_ARCHIVE_INVENTORY_CACHE_CAPACITY: usize = 8;

    // Archive inventory scans parse every canonical message artifact. Cache a
    // small number of clean, committed archive generations so independent
    // mailbox roots do not evict one another on every read.
    static READ_ARCHIVE_INVENTORY_CACHE: LazyLock<Mutex<VecDeque<ReadArchiveInventoryCacheEntry>>> =
        LazyLock::new(|| Mutex::new(VecDeque::new()));

    #[cfg(test)]
    static READ_ARCHIVE_INVENTORY_SCAN_COUNT: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    fn read_archive_head(repo: &git2::Repository) -> Option<git2::Oid> {
        repo.head()
            .ok()?
            .peel_to_commit()
            .ok()
            .map(|commit| commit.id())
    }

    /// Return a cacheable archive signature.
    ///
    /// When the storage crate's persisted per-repo epoch token (GH#235) is
    /// present, the signature is the O(1) epoch stamp — `HEAD`, Git index
    /// stamp, and the on-disk token every mutation window (in any process)
    /// rewrites on both edges — and NO working-tree walk happens. When the
    /// token file is missing or unparsable (an archive last written by an
    /// older version), fall back to the legacy gate: cacheable only when
    /// `projects/` is fully represented by one stable commit, established by a
    /// full `statuses()` walk, because archive writes are durable in the
    /// worktree before the asynchronous Git coalescer advances `HEAD`.
    fn clean_read_archive_signature(storage_root: &Path) -> Option<ReadArchiveSignature> {
        let canonical_root = storage_root.canonicalize().ok()?;
        let repo = git2::Repository::open(&canonical_root).ok()?;
        let canonical_workdir = repo.workdir()?.canonicalize().ok()?;
        if canonical_workdir != canonical_root {
            return None;
        }

        match mcp_agent_mail_storage::archive_epoch_read_stamp(&canonical_root) {
            Ok(Some(stamp)) => {
                return Some(ReadArchiveSignature {
                    storage_root: canonical_root,
                    state: ReadArchiveSignatureState::Epoch(stamp),
                });
            }
            // No epoch token on disk: mixed-version archive — use the legacy
            // full-scan gate below.
            Ok(None) => {}
            // Contention (active mutation window, index.lock, token rewritten
            // mid-sample): scan without caching.
            Err(_) => return None,
        }

        let head_before = read_archive_head(&repo)?;
        let mut status_options = git2::StatusOptions::new();
        status_options
            .show(git2::StatusShow::IndexAndWorkdir)
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .include_ignored(true)
            .recurse_ignored_dirs(true)
            .include_unmodified(false)
            .exclude_submodules(false)
            .pathspec("projects");
        if !repo.statuses(Some(&mut status_options)).ok()?.is_empty() {
            return None;
        }
        let head_after = read_archive_head(&repo)?;
        if head_before != head_after {
            return None;
        }

        Some(ReadArchiveSignature {
            storage_root: canonical_root,
            state: ReadArchiveSignatureState::CleanCommit { head: head_after },
        })
    }

    fn scan_read_archive_inventory(
        storage_root: &Path,
    ) -> mcp_agent_mail_db::ArchiveMessageInventory {
        #[cfg(test)]
        READ_ARCHIVE_INVENTORY_SCAN_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        mcp_agent_mail_db::scan_archive_message_inventory(storage_root)
    }

    fn cached_read_archive_inventory(
        signature: &ReadArchiveSignature,
    ) -> Option<mcp_agent_mail_db::ArchiveMessageInventory> {
        let mut cache = READ_ARCHIVE_INVENTORY_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = cache
            .iter()
            // ubs:ignore — cache generation metadata (path, Git OID and epoch), not an authentication secret.
            .position(|entry| entry.signature == *signature)?;
        let entry = cache.remove(index)?;
        let inventory = entry.inventory.clone();
        cache.push_back(entry);
        drop(cache);
        Some(inventory)
    }

    fn cache_read_archive_inventory(
        signature: ReadArchiveSignature,
        inventory: &mcp_agent_mail_db::ArchiveMessageInventory,
    ) {
        let mut cache = READ_ARCHIVE_INVENTORY_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // ubs:ignore — canonical filesystem paths select cache entries; no secret is compared.
        cache.retain(|entry| entry.signature.storage_root != signature.storage_root);
        cache.push_back(ReadArchiveInventoryCacheEntry {
            signature,
            inventory: inventory.clone(),
        });
        while cache.len() > READ_ARCHIVE_INVENTORY_CACHE_CAPACITY {
            cache.pop_front();
        }
        drop(cache);
    }

    #[must_use]
    pub fn read_archive_inventory(
        storage_root: &Path,
    ) -> mcp_agent_mail_db::ArchiveMessageInventory {
        let Some(signature_before) = clean_read_archive_signature(storage_root) else {
            return scan_read_archive_inventory(storage_root);
        };
        if let Some(inventory) = cached_read_archive_inventory(&signature_before) {
            return inventory;
        }

        // Scan outside the cache mutex. An incomplete scan must be retried on
        // the next read even when the archive generation has not changed.
        let inventory = scan_read_archive_inventory(storage_root);
        if inventory.parse_errors != 0 {
            return inventory;
        }
        // ubs:ignore — compare archive generations (writer epoch or clean Git commit) across the scan.
        if clean_read_archive_signature(storage_root).as_ref() == Some(&signature_before) {
            cache_read_archive_inventory(signature_before, &inventory);
        }
        inventory
    }

    #[cfg(test)]
    pub(crate) static READ_POOL_TEST_LOCK: std::sync::OnceLock<Mutex<()>> =
        std::sync::OnceLock::new();

    #[cfg(test)]
    pub(crate) fn reset_read_archive_inventory_cache() {
        READ_ARCHIVE_INVENTORY_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        READ_ARCHIVE_INVENTORY_SCAN_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn read_archive_inventory_scan_count() -> usize {
        READ_ARCHIVE_INVENTORY_SCAN_COUNT.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    fn read_archive_inventory_cache_len() -> usize {
        READ_ARCHIVE_INVENTORY_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    fn query_read_db_inventory(
        conn: &impl mcp_agent_mail_db::pool::SyncQuery,
    ) -> Result<ReadReconcileInventory, String> {
        let tables = conn
            .query_sync(
                "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('projects','agents','messages')",
                &[],
            )
            .map_err(|err| err.to_string())?;
        let present: BTreeSet<String> = tables
            .iter()
            .filter_map(|row| row.get_named::<String>("name").ok())
            .collect();

        let projects = if present.contains("projects") {
            let rows = conn
                .query_sync("SELECT COUNT(*) AS project_count FROM projects", &[])
                .map_err(|err| err.to_string())?;
            rows.first()
                .and_then(|row| row.get_named::<i64>("project_count").ok())
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(0)
        } else {
            0
        };
        let agents = if present.contains("agents") {
            let rows = conn
                .query_sync("SELECT COUNT(*) AS agent_count FROM agents", &[])
                .map_err(|err| err.to_string())?;
            rows.first()
                .and_then(|row| row.get_named::<i64>("agent_count").ok())
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(0)
        } else {
            0
        };
        let (messages, max_message_id) = if present.contains("messages") {
            let rows = conn
                .query_sync(mcp_agent_mail_db::pool::MESSAGE_COUNT_AND_NEWEST_SQL, &[])
                .map_err(|err| err.to_string())?;
            let Some(row) = rows.first() else {
                return Err("no rows returned from read message inventory query".to_string());
            };
            (
                row.get_named::<i64>("message_count")
                    .ok()
                    .and_then(|count| usize::try_from(count).ok())
                    .unwrap_or(0),
                row.get_named::<i64>("max_id").unwrap_or(0),
            )
        } else {
            (0, 0)
        };
        let project_identities = if present.contains("projects") {
            mcp_agent_mail_db::collect_db_project_identities(conn).map_err(|err| err.to_string())?
        } else {
            BTreeSet::new()
        };

        Ok(ReadReconcileInventory {
            projects,
            agents,
            messages,
            max_message_id,
            project_identities,
        })
    }

    #[must_use]
    pub const fn read_archive_inventory_has_state(
        archive: &mcp_agent_mail_db::ArchiveMessageInventory,
    ) -> bool {
        archive.projects > 0 || archive.agents > 0 || archive.unique_message_ids > 0
    }

    pub(crate) fn archive_storage_root_is_authoritative_for_sqlite_path(
        storage_root: &Path,
        sqlite_path: &Path,
    ) -> bool {
        !mcp_agent_mail_core::config::is_default_storage_root(storage_root)
            || sqlite_path.starts_with(storage_root)
    }

    pub(crate) fn read_archive_is_ahead(
        storage_root: &Path,
        sqlite_path: &Path,
        conn: &impl mcp_agent_mail_db::pool::SyncQuery,
        archive: &mcp_agent_mail_db::ArchiveMessageInventory,
    ) -> Result<bool, String> {
        if !archive_storage_root_is_authoritative_for_sqlite_path(storage_root, sqlite_path) {
            return Ok(false);
        }

        if archive.parse_errors != 0 {
            return Err(format!(
                "archive inventory is incomplete: {} unreadable or malformed artifacts or directory entries",
                archive.parse_errors
            ));
        }
        if archive.projects == 0 && archive.agents == 0 && archive.unique_message_ids == 0 {
            return Ok(false);
        }

        let db_inventory = query_read_db_inventory(conn)?;
        let archive_message_count = archive.unique_message_ids;
        let archive_max_id = archive.latest_message_id.unwrap_or(0);
        let missing_archive_projects = mcp_agent_mail_db::archive_missing_project_identities(
            archive,
            &db_inventory.project_identities,
        );

        let archive_metadata_ahead =
            mcp_agent_mail_db::pool::archive_metadata_advantage_is_decisive(
                archive.projects,
                archive.agents,
                archive_message_count,
                archive.latest_message_id,
                db_inventory.projects,
                db_inventory.agents,
                db_inventory.messages,
                db_inventory.max_message_id,
                &missing_archive_projects,
            );

        Ok(archive_message_count > db_inventory.messages
            || archive_max_id > db_inventory.max_message_id
            || archive_metadata_ahead)
    }

    pub struct ToolReadPool {
        pool: mcp_agent_mail_db::DbPool,
        snapshot: Option<Arc<crate::archive_read::SharedSnapshot>>,
    }

    impl ToolReadPool {
        pub(crate) const fn live(pool: mcp_agent_mail_db::DbPool) -> Self {
            Self {
                pool,
                snapshot: None,
            }
        }

        fn snapshot(snapshot: Arc<crate::archive_read::SharedSnapshot>) -> Self {
            Self {
                pool: snapshot.pool(),
                snapshot: Some(snapshot),
            }
        }

        /// Snapshot-local IDs cannot authorize writes to either database.
        pub(crate) fn live_sqlite_path(&self) -> Option<&str> {
            self.snapshot.is_none().then(|| self.pool.sqlite_path())
        }

        /// The acquired mailbox source, stable across private snapshot rebuilds.
        /// This is read identity only; it does not authorize live mutations.
        pub(crate) fn source_sqlite_path(&self) -> &Path {
            self.snapshot.as_ref().map_or_else(
                || Path::new(self.pool.sqlite_path()),
                |snapshot| snapshot.source_sqlite_path(),
            )
        }

        /// Missing archive receipts mean unknown state, not unread/unacknowledged.
        /// Historical content remains readable, but receipt-filtered consumers
        /// must not replay old notifications from a lossy reconstructed view.
        pub(crate) fn require_receipt_state(&self) -> McpResult<()> {
            if self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| !snapshot.has_preserved_receipt_state())
            {
                return Err(legacy_tool_error(
                    "RECOVERY_STATE_UNAVAILABLE",
                    "Archive fallback cannot establish read/ack state; unread-only and overdue-ack inbox reads are unavailable until the mailbox is recovered. Unfiltered message history remains readable.",
                    true,
                    json!({"source": "archive_snapshot", "unavailable_state": ["read_ts", "ack_ts"]}),
                ));
            }
            Ok(())
        }
    }

    impl std::ops::Deref for ToolReadPool {
        type Target = mcp_agent_mail_db::DbPool;

        fn deref(&self) -> &Self::Target {
            &self.pool
        }
    }

    /// Check whether the live `SQLite` database is suspect (`DegradedReadOnly` or
    /// worse) according to a fast mailbox verdict. Returns `true` when read
    /// surfaces should fall back to archive snapshots instead of the
    /// potentially corrupt live file.
    pub(crate) fn live_db_is_suspect(
        database_url: &str,
        storage_root: &Path,
        sqlite_path: &Path,
    ) -> bool {
        if !archive_storage_root_is_authoritative_for_sqlite_path(storage_root, sqlite_path) {
            return false;
        }

        let verdict = mcp_agent_mail_db::compute_mailbox_verdict(
            database_url,
            storage_root,
            &mcp_agent_mail_db::VerdictOptions::fast(),
        );
        let durability = mcp_agent_mail_db::DurabilityState::from_mailbox_state(verdict.state);
        let prefer_archive =
            mcp_agent_mail_db::verdict_prefers_archive_snapshot_reads_for_primary_read_surface(
                &verdict,
                sqlite_path,
            );
        if prefer_archive && durability.allows_reads() {
            // DegradedReadOnly — reads should come from archive snapshots.
            tracing::info!(
                verdict_state = %verdict.state,
                durability_state = %durability,
                "live SQLite is suspect; read surfaces will prefer archive snapshots"
            );
            true
        } else if prefer_archive && !durability.allows_reads() {
            // Corrupt / Recovering — reads are fully blocked on the live path,
            // so we should also try archive snapshots as a last resort.
            tracing::warn!(
                verdict_state = %verdict.state,
                durability_state = %durability,
                "live SQLite is corrupt/recovering; read surfaces will attempt archive snapshot fallback"
            );
            true
        } else {
            false
        }
    }

    fn open_read_db_pool(
        cx: &asupersync::Cx,
    ) -> Result<Option<ToolReadPool>, crate::archive_read::AcquireError> {
        if cx.is_cancel_requested() {
            return Err(crate::archive_read::AcquireError::Cancelled);
        }
        let config = Config::from_env();
        if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&config.database_url) {
            return Ok(None);
        }

        let sqlite_path =
            mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&config.database_url)
                .map_err(|error| crate::archive_read::AcquireError::Failed(error.to_string()))?
                .canonical_path;
        if sqlite_path == ":memory:" {
            return Ok(None);
        }

        let resolved_path = PathBuf::from(&sqlite_path);
        if !archive_storage_root_is_authoritative_for_sqlite_path(
            &config.storage_root,
            &resolved_path,
        ) {
            return Ok(None);
        }
        crate::archive_read::acquire_if_needed(
            &config.storage_root,
            &resolved_path,
            &config.database_url,
            cx,
        )
        .map(|snapshot| snapshot.map(ToolReadPool::snapshot))
    }

    pub async fn get_read_db_pool(cx: &asupersync::Cx) -> McpResult<ToolReadPool> {
        match open_read_db_pool(cx) {
            Ok(Some(pool)) => Ok(pool),
            Ok(None) => get_live_read_db_pool().map(ToolReadPool::live),
            Err(crate::archive_read::AcquireError::Cancelled) => Err(McpError::request_cancelled()),
            Err(crate::archive_read::AcquireError::Busy(message)) => {
                Err(db_error_to_mcp_error(DbError::ResourceBusy(message)))
            }
            Err(crate::archive_read::AcquireError::TimedOut(message)) => Err(legacy_tool_error(
                "SNAPSHOT_TIMEOUT",
                message,
                true,
                json!({"timeout_seconds": 120}),
            )),
            Err(crate::archive_read::AcquireError::Failed(message)) => {
                Err(read_pool_setup_error_to_mcp_error(message))
            }
        }
    }

    /// Placeholder patterns that indicate unconfigured hooks/settings.
    const PLACEHOLDER_PATTERNS: &[&str] = &[
        "YOUR_PROJECT_PATH",
        "YOUR_PROJECT_KEY",
        "YOUR_PROJECT",
        "PLACEHOLDER",
        "<PROJECT>",
        "{PROJECT}",
        "$PROJECT",
    ];

    /// Compute similarity ratio between two strings (0.0 to 1.0).
    ///
    /// Mimics Python's `difflib.SequenceMatcher.ratio()` which returns
    /// `2.0 * matching_chars / total_chars`.
    fn similarity_score(a: &str, b: &str) -> f64 {
        let a_bytes = a.as_bytes();
        let b_bytes = b.as_bytes();
        let total = a_bytes.len() + b_bytes.len();
        if total == 0 {
            return 1.0;
        }
        // LCS-based matching count (same algorithm as SequenceMatcher)
        let m = a_bytes.len();
        let n = b_bytes.len();
        // Use DP for LCS length
        let mut prev = vec![0usize; n + 1];
        let mut curr = vec![0usize; n + 1];
        for i in 1..=m {
            for j in 1..=n {
                curr[j] =
                    if a_bytes[i - 1].to_ascii_lowercase() == b_bytes[j - 1].to_ascii_lowercase() {
                        prev[j - 1] + 1
                    } else {
                        prev[j].max(curr[j - 1])
                    };
            }
            std::mem::swap(&mut prev, &mut curr);
            curr.fill(0);
        }
        #[allow(clippy::cast_precision_loss)]
        let lcs_len = prev[n] as f64;
        let Ok(total_u32) = u32::try_from(total) else {
            return 0.0;
        };
        2.0 * lcs_len / f64::from(total_u32)
    }

    /// Find projects with similar slugs/names.
    async fn find_similar_projects(
        ctx: &McpContext,
        pool: &DbPool,
        identifier: &str,
        limit: usize,
        min_score: f64,
    ) -> Vec<(String, String, f64)> {
        let slug = mcp_agent_mail_core::slugify(identifier);
        // Real rows only: this runs on the NOT_FOUND path, where the orphan
        // placeholder augmentation's full anti-join scans would dominate the
        // error's latency and `[unknown-project-N]` names make no sense as
        // "did you mean" suggestions.
        let out = mcp_agent_mail_db::queries::list_project_rows(ctx.cx(), pool).await;
        let asupersync::Outcome::Ok(projects) = out else {
            return Vec::new();
        };
        let mut suggestions: Vec<(String, String, f64)> = Vec::new();
        for p in &projects {
            let slug_score = similarity_score(&slug, &p.slug);
            let key_score = if p.human_key.is_empty() {
                0.0
            } else {
                similarity_score(identifier, &p.human_key)
            };
            let best = slug_score.max(key_score);
            if best >= min_score {
                suggestions.push((p.slug.clone(), p.human_key.clone(), best));
            }
        }
        suggestions.sort_by(|a, b| {
            b.2.total_cmp(&a.2)
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.cmp(&b.1))
        });
        suggestions.truncate(limit);
        suggestions
    }

    #[allow(clippy::too_many_lines)]
    pub async fn resolve_project(
        ctx: &McpContext,
        pool: &DbPool,
        project_key: &str,
    ) -> McpResult<mcp_agent_mail_db::ProjectRow> {
        resolve_project_with_mode(ctx, pool, project_key, true).await
    }

    /// Resolve a project that must already exist without allowing a read
    /// request to create it.
    ///
    /// This is the companion to the query-only read lane: absolute project keys
    /// are looked up by `human_key` rather than flowing through `ensure_project`.
    pub async fn resolve_existing_project(
        ctx: &McpContext,
        pool: &DbPool,
        project_key: &str,
    ) -> McpResult<mcp_agent_mail_db::ProjectRow> {
        resolve_project_with_mode(ctx, pool, project_key, false).await
    }

    #[allow(clippy::too_many_lines)]
    async fn resolve_project_with_mode(
        ctx: &McpContext,
        pool: &DbPool,
        project_key: &str,
        allow_create: bool,
    ) -> McpResult<mcp_agent_mail_db::ProjectRow> {
        // 1. Empty/whitespace check
        if project_key.is_empty() || project_key.trim().is_empty() {
            return Err(legacy_tool_error(
                "INVALID_ARGUMENT",
                "Project identifier cannot be empty. Provide a project path like '/data/projects/myproject' or a slug like 'myproject'.",
                true,
                json!({"parameter": "project_key", "provided": format!("{project_key:?}")}),
            ));
        }

        let raw_identifier = project_key.trim();

        // 2. Placeholder detection
        let identifier_upper = raw_identifier.to_ascii_uppercase();
        for pattern in PLACEHOLDER_PATTERNS {
            if identifier_upper.contains(pattern) || identifier_upper == *pattern {
                return Err(legacy_tool_error(
                    "CONFIGURATION_ERROR",
                    format!(
                        "Detected placeholder value '{raw_identifier}' instead of a real project path. \
                         This typically means a hook or integration script hasn't been configured yet. \
                         Replace placeholder values in your .claude/settings.json or environment variables \
                         with actual project paths like '/Users/you/projects/myproject'."
                    ),
                    true,
                    json!({
                        "parameter": "project_key",
                        "provided": raw_identifier,
                        "detected_placeholder": pattern,
                        "fix_hint": "Update AGENT_MAIL_PROJECT or project_key in your configuration",
                    }),
                ));
            }
        }

        // Delegate to the queries layer, which is cache-first against the
        // *pool-scoped* cache. The previous code path consulted the unscoped
        // (`scope = ""`) cache here as a pre-check and wrote every resolved
        // project back to it. Unscoped entries are invisible to
        // `invalidate_scope` (which only ever runs with
        // "{identity}@{generation}" scopes), so a numeric `project.id` cached
        // here survived every pool retirement and recovery promotion for the
        // full cache TTL — and could even originate from an archive-snapshot
        // read pool whose reconstructed rowids never matched the live file.
        // Write tools then minted placeholder agents and agent_links against
        // the stale id (mcp_agent_mail_rust#219). Same split-brain class as
        // the agent-side fix for mcp_agent_mail_rust#106: always go through
        // the scoped path so the cache key matches the pool the SQL will
        // actually run against.
        let is_absolute = std::path::Path::new(raw_identifier).is_absolute();
        let write_config = allow_create
            .then(mcp_agent_mail_core::Config::get)
            .filter(|config| pool.storage_root() == config.storage_root);
        if is_absolute && let Some(config) = &write_config {
            // Slug normalization can map two distinct paths onto an existing
            // row. Check the caller's path before that lookup loses it.
            crate::identity::require_project_mailbox(config, raw_identifier)?;
        }
        let out = if is_absolute && allow_create {
            mcp_agent_mail_db::queries::ensure_project(ctx.cx(), pool, raw_identifier).await
        } else if is_absolute {
            mcp_agent_mail_db::queries::get_project_by_human_key(ctx.cx(), pool, raw_identifier)
                .await
        } else {
            mcp_agent_mail_db::queries::get_project_by_slug(ctx.cx(), pool, raw_identifier).await
        };

        match db_outcome_to_mcp_result(out) {
            Ok(project) => {
                // Existing slugs (including historical split archives) must
                // follow the same write policy as new absolute keys.
                if let Some(config) = &write_config
                    && project.human_key != raw_identifier
                {
                    crate::identity::require_project_mailbox(config, &project.human_key)?;
                }
                Ok(project)
            }
            Err(e) => {
                // Only enhance NOT_FOUND errors with fuzzy suggestions
                let is_not_found = e
                    .data
                    .as_ref()
                    .and_then(|d| d["error"]["type"].as_str())
                    .is_some_and(|t| t == "NOT_FOUND");

                if !is_not_found {
                    return Err(e);
                }

                // 3/4. NOT_FOUND: try fuzzy suggestions
                let slug = mcp_agent_mail_core::slugify(raw_identifier);
                let suggestions = find_similar_projects(ctx, pool, raw_identifier, 5, 0.4).await;

                if suggestions.is_empty() {
                    Err(legacy_tool_error(
                        "NOT_FOUND",
                        format!(
                            "Project '{raw_identifier}' not found and no similar projects exist. \
                             Use ensure_project to create a new project first. \
                             Example: ensure_project(human_key='/path/to/your/project')"
                        ),
                        true,
                        json!({"identifier": raw_identifier, "slug_searched": slug}),
                    ))
                } else {
                    let suggestion_text = suggestions
                        .iter()
                        .take(3)
                        .map(|s| format!("'{}'", s.0))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let suggestions_data: Vec<serde_json::Value> = suggestions
                        .iter()
                        .map(|s| {
                            json!({
                                "slug": s.0,
                                "human_key": s.1,
                                "score": (s.2 * 100.0).round() / 100.0,
                            })
                        })
                        .collect();
                    Err(legacy_tool_error(
                        "NOT_FOUND",
                        format!(
                            "Project '{raw_identifier}' not found. Did you mean: {suggestion_text}? \
                             Use ensure_project to create a new project, or check spelling."
                        ),
                        true,
                        json!({
                            "identifier": raw_identifier,
                            "slug_searched": slug,
                            "suggestions": suggestions_data,
                        }),
                    ))
                }
            }
        }
    }

    /// Agent placeholder patterns that indicate unconfigured hooks/settings.
    const AGENT_PLACEHOLDER_PATTERNS: &[&str] = &[
        "YOUR_AGENT",
        "YOUR_AGENT_NAME",
        "AGENT_NAME",
        "PLACEHOLDER",
        "<AGENT>",
        "{AGENT}",
        "$AGENT",
    ];

    /// Find agents with similar names in a project.
    async fn find_similar_agents(
        ctx: &McpContext,
        pool: &DbPool,
        project_id: i64,
        name: &str,
        limit: usize,
        min_score: f64,
    ) -> Vec<(String, f64)> {
        let out = mcp_agent_mail_db::queries::list_agents(ctx.cx(), pool, project_id).await;
        let asupersync::Outcome::Ok(agents) = out else {
            return Vec::new();
        };
        let mut suggestions: Vec<(String, f64)> = Vec::new();
        for a in &agents {
            let score = similarity_score(name, &a.name);
            if score >= min_score {
                suggestions.push((a.name.clone(), score));
            }
        }
        suggestions.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        suggestions.truncate(limit);
        suggestions
    }

    /// List agent names in a project (up to `limit`).
    async fn list_project_agent_names(
        ctx: &McpContext,
        pool: &DbPool,
        project_id: i64,
        limit: usize,
    ) -> (Vec<String>, usize) {
        let out = mcp_agent_mail_db::queries::list_agents(ctx.cx(), pool, project_id).await;
        let asupersync::Outcome::Ok(agents) = out else {
            return (Vec::new(), 0);
        };
        let total = agents.len();
        let names: Vec<String> = agents.into_iter().take(limit).map(|a| a.name).collect();
        (names, total)
    }

    #[allow(clippy::too_many_lines)]
    pub async fn resolve_agent(
        ctx: &McpContext,
        pool: &DbPool,
        project_id: i64,
        agent_name: &str,
        project_slug: &str,
        project_human_key: &str,
    ) -> McpResult<mcp_agent_mail_db::AgentRow> {
        // 1. Empty/whitespace check
        if agent_name.is_empty() || agent_name.trim().is_empty() {
            return Err(legacy_tool_error(
                "INVALID_ARGUMENT",
                format!(
                    "Agent name cannot be empty. Provide a valid agent name for project '{project_human_key}'."
                ),
                true,
                json!({"parameter": "agent_name", "provided": format!("{agent_name:?}"), "project": project_slug}),
            ));
        }

        let name_raw = agent_name.trim();
        // Normalize name if it follows the adj+noun pattern, otherwise keep as-is.
        let name_norm = mcp_agent_mail_core::models::normalize_agent_name(name_raw)
            .unwrap_or_else(|| name_raw.to_string());
        let name = &name_norm;

        // 2. Agent placeholder detection
        let name_upper = name.to_ascii_uppercase();
        for pattern in AGENT_PLACEHOLDER_PATTERNS {
            if name_upper.contains(pattern) || name_upper == *pattern {
                return Err(legacy_tool_error(
                    "CONFIGURATION_ERROR",
                    format!(
                        "Detected placeholder value '{name}' instead of a real agent name. \
                         This typically means a hook or integration script hasn't been configured yet. \
                         Replace placeholder values with your actual agent name (e.g., 'BlueMountain')."
                    ),
                    true,
                    json!({
                        "parameter": "agent_name",
                        "provided": name,
                        "detected_placeholder": pattern,
                        "fix_hint": "Update AGENT_MAIL_AGENT or agent_name in your configuration",
                    }),
                ));
            }
        }

        // Delegate to queries::get_agent, which is itself cache-first against
        // the *pool-scoped* cache. The previous code path also consulted the
        // unscoped (`scope = ""`) cache here as a pre-check, but the unscoped
        // entries are populated by `register_agent` / `create_agent_identity`
        // against the live write pool, while `fetch_inbox` (and similar reads)
        // run against an archive-aware read pool whose `sqlite_identity_key`
        // can differ. That split-brain caused agent IDs from the live pool to
        // be served for archive-pool reads, returning rows for the wrong
        // recipient (mcp_agent_mail_rust#106). Always go through the scoped
        // path so the cache key matches the pool the SQL will actually run
        // against.
        let out = mcp_agent_mail_db::queries::get_agent(ctx.cx(), pool, project_id, name).await;

        match db_outcome_to_mcp_result(out) {
            Ok(agent) => {
                // Cache entries resolve names, but cannot establish a session
                // actor's current incarnation. Another process or recovery can
                // reuse the same id/name while a prior row remains cached.
                // Read the canonical row before any downstream actor check;
                // ordinary trusted-local mode keeps its cache-first path.
                if crate::session_identity::enabled() {
                    crate::identity::refresh_credential_agent(ctx, pool, &agent).await
                } else {
                    Ok(agent)
                }
            }
            Err(e) => {
                // Only enhance NOT_FOUND errors with suggestions
                let is_not_found = e
                    .data
                    .as_ref()
                    .and_then(|d| d["error"]["type"].as_str())
                    .is_some_and(|t| t == "NOT_FOUND");

                if !is_not_found {
                    return Err(e);
                }

                // Check for common agent name mistakes
                let mistake = mcp_agent_mail_core::detect_agent_name_mistake(name);
                let mistake_hint = mistake
                    .as_ref()
                    .map(|(_, msg)| format!("\n\nHINT: {msg}"))
                    .unwrap_or_default();
                let mistake_type = mistake.as_ref().map(|(t, _)| *t);

                let suggestions = find_similar_agents(ctx, pool, project_id, name, 5, 0.4).await;
                let (available_agents, total_agents) =
                    list_project_agent_names(ctx, pool, project_id, 10).await;

                let error_type = mistake_type.unwrap_or("NOT_FOUND");

                if !suggestions.is_empty() {
                    // 3. Agent not found WITH suggestions
                    let suggestion_text = suggestions
                        .iter()
                        .take(3)
                        .map(|s| format!("'{}'", s.0))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let suggestions_data: Vec<serde_json::Value> = suggestions
                        .iter()
                        .map(|s| json!({"name": s.0, "score": (s.1 * 100.0).round() / 100.0}))
                        .collect();
                    Err(legacy_tool_error(
                        error_type,
                        format!(
                            "Agent '{name}' not found in project '{project_human_key}'. \
                             Did you mean: {suggestion_text}? \
                             Agent names are case-insensitive but must match exactly.{mistake_hint}"
                        ),
                        true,
                        json!({
                            "agent_name": name,
                            "project": project_slug,
                            "suggestions": suggestions_data,
                            "available_agents": available_agents,
                            "mistake_type": mistake_type,
                        }),
                    ))
                } else if !available_agents.is_empty() {
                    // 4. Agent not found, agents exist but no match
                    let agents_list = available_agents
                        .iter()
                        .take(5)
                        .map(|a| format!("'{a}'"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let more_text = if total_agents > 5 {
                        format!(" and {} more", total_agents - 5)
                    } else {
                        String::new()
                    };
                    Err(legacy_tool_error(
                        error_type,
                        format!(
                            "Agent '{name}' not found in project '{project_human_key}'. \
                             Available agents: {agents_list}{more_text}. \
                             Use register_agent to create a new agent identity.{mistake_hint}"
                        ),
                        true,
                        json!({
                            "agent_name": name,
                            "project": project_slug,
                            "available_agents": available_agents,
                            "mistake_type": mistake_type,
                        }),
                    ))
                } else {
                    // 5. No agents in project
                    Err(legacy_tool_error(
                        error_type,
                        format!(
                            "Agent '{name}' not found. Project '{project_human_key}' has no registered agents yet. \
                             Use register_agent to create an agent identity first \
                             (omit 'name' to auto-generate a valid one). \
                             Example: register_agent(project_key='{project_slug}', \
                             program='claude-code', model='opus-4'){mistake_hint}"
                        ),
                        true,
                        json!({
                            "agent_name": name,
                            "project": project_slug,
                            "available_agents": Vec::<String>::new(),
                            "mistake_type": mistake_type,
                        }),
                    ))
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::Mutex;

        fn run_async<F, Fut, T>(f: F) -> T
        where
            F: FnOnce(asupersync::Cx) -> Fut,
            Fut: std::future::Future<Output = T>,
        {
            let cx = asupersync::Cx::for_testing();
            let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                .build()
                .expect("build test runtime");
            runtime.block_on(f(cx))
        }

        #[test]
        fn bootstrap_checkout_polling_preserves_context_and_drops_cancelled_work() {
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::task::Poll;
            use std::time::Duration;

            struct OwnedCheckout(Arc<AtomicBool>);

            impl Drop for OwnedCheckout {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }

            for case in ["request", "ambient", "completed", "timeout", "panic"] {
                let outer = Cx::for_testing();
                let _outer = Cx::set_current(Some(outer.clone()));
                let request_cx = Cx::for_testing();
                let ctx = McpContext::new(request_cx.clone(), 1);
                let cancellation = ctx.request_cancellation();
                let dropped = Arc::new(AtomicBool::new(false));
                let mut owned = Some(OwnedCheckout(Arc::clone(&dropped)));
                let future = std::future::poll_fn(move |_| match case {
                    "request" => {
                        cancellation.cancel();
                        Poll::Pending
                    }
                    "ambient" => {
                        // This must be the exact request context installed by
                        // the bridge, not the unrelated surrounding context.
                        Cx::current().unwrap().set_cancel_requested(true);
                        Poll::Pending
                    }
                    "completed" => {
                        cancellation.cancel();
                        Poll::Ready(owned.take().unwrap())
                    }
                    "timeout" => Poll::Pending,
                    "panic" => panic!("checkout poll panicked"),
                    _ => unreachable!(),
                });
                // The closure owns the checkout. Both a pending drop and a
                // completed-but-cancelled result must release it.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _current = Cx::set_current(Some(request_cx.clone()));
                    poll_bootstrap_checkout(
                        Duration::from_millis(5),
                        || ensure_request_live(&ctx),
                        || {
                            db_error_to_mcp_error(DbError::ResourceBusy(
                                "bootstrap checkout test timeout".into(),
                            ))
                        },
                        future,
                    )
                }));
                match (case, outcome) {
                    ("panic", Err(_)) => {}
                    ("timeout", Ok(Err(error))) => {
                        assert_eq!(tool_error_code(&error), Some("RESOURCE_BUSY"));
                    }
                    ("request" | "ambient" | "completed", Ok(Err(error))) => {
                        assert_eq!(error.code, McpErrorCode::RequestCancelled);
                    }
                    _ => panic!("unexpected bootstrap polling outcome for {case}"),
                }
                assert!(
                    dropped.load(Ordering::Acquire),
                    "{case} retained checkout ownership"
                );
                assert!(
                    !outer.is_cancel_requested(),
                    "{case} cancelled the outer context"
                );
                assert!(!Cx::current().unwrap().is_cancel_requested());
                assert_eq!(request_cx.is_cancel_requested(), case == "ambient");
            }
        }

        #[test]
        fn process_env_overrides_bypass_stale_dependency_config_cache() {
            Config::reset_cached();
            assert!(
                !Config::get().worktrees_enabled,
                "default test config should leave worktrees disabled"
            );

            mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("WORKTREES_ENABLED", "true")],
                || {
                    assert!(
                        Config::get().worktrees_enabled,
                        "dependency users of with_process_env_overrides_for_test must not reuse stale cached Config"
                    );
                },
            );

            Config::reset_cached();
        }

        fn write_inventory_message(storage_root: &Path, file_id: i64, message_id: i64) {
            let project_dir = storage_root.join("projects").join("cache-project");
            let message_dir = project_dir.join("messages").join("2026").join("07");
            std::fs::create_dir_all(&message_dir).expect("create message directory");
            std::fs::write(
                project_dir.join("project.json"),
                r#"{"slug":"cache-project","human_key":"/cache-project"}"#,
            )
            .expect("write project metadata");
            std::fs::write(
                message_dir.join(format!("2026-07-14T00-00-00Z__cached__{file_id}.md")),
                format!(
                    r#"---json
{{
  "id": {message_id},
  "from": "Alice",
  "to": [],
  "subject": "Cached",
  "importance": "normal",
  "created_ts": "2026-07-14T00:00:00Z"
}}
---

body
"#
                ),
            )
            .expect("write canonical message");
        }

        fn commit_archive_tree(repo: &git2::Repository, message: &str) {
            let mut index = repo.index().expect("open git index");
            index
                .add_all(["projects"], git2::IndexAddOption::DEFAULT, None)
                .expect("stage archive tree");
            index.write().expect("write git index");
            let tree_id = index.write_tree().expect("write git tree");
            let tree = repo.find_tree(tree_id).expect("load git tree");
            let signature =
                git2::Signature::now("test", "test@example.com").expect("build git signature");
            let parent = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
            let parents = parent.iter().collect::<Vec<_>>();
            repo.commit(
                Some("HEAD"),
                &signature,
                &signature,
                message,
                &tree,
                &parents,
            )
            .expect("commit archive tree");
        }

        #[test]
        fn read_archive_inventory_cache_never_hides_uncommitted_archive_state() {
            let _guard = READ_POOL_TEST_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reset_read_archive_inventory_cache();

            let temp = tempfile::tempdir().expect("tempdir");
            let storage_root = temp.path().join("archive");
            let repo = git2::Repository::init(&storage_root).expect("init archive repo");

            write_inventory_message(&storage_root, 1, 1);
            commit_archive_tree(&repo, "add first message");
            assert_eq!(
                read_archive_inventory(&storage_root).latest_message_id,
                Some(1)
            );
            assert_eq!(read_archive_inventory_scan_count(), 1);

            assert_eq!(
                read_archive_inventory(&storage_root).latest_message_id,
                Some(1)
            );
            assert_eq!(
                read_archive_inventory_scan_count(),
                1,
                "a clean, unchanged HEAD should reuse the cached inventory"
            );

            write_inventory_message(&storage_root, 2, 2);
            assert_eq!(read_archive_inventory(&storage_root).unique_message_ids, 2);
            assert_eq!(read_archive_inventory_scan_count(), 2);
            assert_eq!(read_archive_inventory(&storage_root).unique_message_ids, 2);
            assert_eq!(
                read_archive_inventory_scan_count(),
                3,
                "a dirty worktree must never populate or reuse the cache"
            );

            commit_archive_tree(&repo, "add second message");
            assert_eq!(read_archive_inventory(&storage_root).unique_message_ids, 2);
            assert_eq!(read_archive_inventory_scan_count(), 4);
            assert_eq!(read_archive_inventory(&storage_root).unique_message_ids, 2);
            assert_eq!(read_archive_inventory_scan_count(), 4);

            write_inventory_message(&storage_root, 1, 9);
            assert_eq!(
                read_archive_inventory(&storage_root).latest_message_id,
                Some(9)
            );
            assert_eq!(
                read_archive_inventory_scan_count(),
                5,
                "modifying a tracked archive artifact must bypass the cached HEAD"
            );

            reset_read_archive_inventory_cache();
        }

        #[test]
        fn read_archive_inventory_does_not_cache_incomplete_scans() {
            let _guard = READ_POOL_TEST_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reset_read_archive_inventory_cache();

            let temp = tempfile::tempdir().expect("tempdir");
            let storage_root = temp.path().join("archive");
            let repo = git2::Repository::init(&storage_root).expect("init archive repo");
            write_inventory_message(&storage_root, 1, 1);
            let malformed = storage_root.join("projects/demo/messages/2026/02/bad.md");
            std::fs::create_dir_all(malformed.parent().unwrap()).unwrap();
            std::fs::write(&malformed, "---json\n{broken\n---\n").unwrap();
            commit_archive_tree(&repo, "retain malformed archive evidence");

            assert_eq!(read_archive_inventory(&storage_root).parse_errors, 1);
            assert_eq!(read_archive_inventory(&storage_root).parse_errors, 1);
            assert_eq!(
                read_archive_inventory_scan_count(),
                2,
                "an unchanged archive token does not prove a failed scan is complete"
            );
            assert_eq!(read_archive_inventory_cache_len(), 0);
            reset_read_archive_inventory_cache();
        }

        /// Seed the persisted per-repo mutation epoch token (GH#235) exactly
        /// as a storage-crate mutation window would leave it on disk.
        fn seed_epoch_token(storage_root: &Path, token_hex: &str) {
            std::fs::write(
                storage_root
                    .join(".git")
                    .join(mcp_agent_mail_storage::ARCHIVE_EPOCH_FILE_NAME),
                format!("1{token_hex}"),
            )
            .expect("write epoch token");
        }

        #[test]
        fn read_archive_inventory_epoch_token_rewrite_invalidates_cache() {
            let _guard = READ_POOL_TEST_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reset_read_archive_inventory_cache();

            let temp = tempfile::tempdir().expect("tempdir");
            let storage_root = temp.path().join("archive");
            let repo = git2::Repository::init(&storage_root).expect("init archive repo");
            write_inventory_message(&storage_root, 1, 1);
            commit_archive_tree(&repo, "add first message");
            seed_epoch_token(&storage_root, &"aa".repeat(16));

            assert_eq!(
                read_archive_inventory(&storage_root).latest_message_id,
                Some(1)
            );
            assert_eq!(read_archive_inventory_scan_count(), 1);
            assert_eq!(
                read_archive_inventory(&storage_root).latest_message_id,
                Some(1)
            );
            assert_eq!(
                read_archive_inventory_scan_count(),
                1,
                "a stable epoch token must reuse the cached inventory"
            );

            // Simulate a writer in ANOTHER process: only the token file
            // changes (no in-process mutation epoch bump). Two signature
            // samples straddling the rewrite must disagree, so the inventory
            // is never served from cache.
            let signature_before = clean_read_archive_signature(&storage_root)
                .expect("epoch-token signature must be available");
            seed_epoch_token(&storage_root, &"bb".repeat(16));
            let signature_after = clean_read_archive_signature(&storage_root)
                .expect("epoch-token signature must be available");
            assert_ne!(
                signature_before, signature_after,
                "an externally rewritten token must change the read signature"
            );

            assert_eq!(
                read_archive_inventory(&storage_root).latest_message_id,
                Some(1)
            );
            assert_eq!(
                read_archive_inventory_scan_count(),
                2,
                "a cross-process token rewrite must invalidate the cached inventory"
            );

            reset_read_archive_inventory_cache();
        }

        #[test]
        fn read_archive_inventory_epoch_token_replaces_statuses_walk_for_uncommitted_writes() {
            let _guard = READ_POOL_TEST_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reset_read_archive_inventory_cache();

            let temp = tempfile::tempdir().expect("tempdir");
            let storage_root = temp.path().join("archive");
            let repo = git2::Repository::init(&storage_root).expect("init archive repo");
            write_inventory_message(&storage_root, 1, 1);
            commit_archive_tree(&repo, "add first message");
            seed_epoch_token(&storage_root, &"cc".repeat(16));

            assert_eq!(
                read_archive_inventory(&storage_root).latest_message_id,
                Some(1)
            );
            assert_eq!(read_archive_inventory_scan_count(), 1);

            // A cross-process uncommitted archive write: durable in the
            // worktree, invisible to HEAD/index, signaled ONLY through the
            // token file — exactly what the statuses() walk used to catch.
            write_inventory_message(&storage_root, 2, 2);
            seed_epoch_token(&storage_root, &"dd".repeat(16));
            assert_eq!(read_archive_inventory(&storage_root).unique_message_ids, 2);
            assert_eq!(
                read_archive_inventory_scan_count(),
                2,
                "the token rewrite alone must surface the uncommitted write"
            );

            // With the token stable, even a dirty worktree is cacheable: the
            // token — not a working-tree walk — is the mutation authority.
            assert_eq!(read_archive_inventory(&storage_root).unique_message_ids, 2);
            assert_eq!(
                read_archive_inventory_scan_count(),
                2,
                "a dirty worktree with a stable token must reuse the cache"
            );

            reset_read_archive_inventory_cache();
        }

        #[test]
        fn read_archive_inventory_cache_is_bounded_and_scoped_by_canonical_root() {
            let _guard = READ_POOL_TEST_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reset_read_archive_inventory_cache();

            let temp = tempfile::tempdir().expect("tempdir");
            let mut roots = Vec::new();
            for index in 0..=READ_ARCHIVE_INVENTORY_CACHE_CAPACITY {
                let root = temp.path().join(format!("archive-{index}"));
                let repo = git2::Repository::init(&root).expect("init archive");
                let message_id = i64::try_from(index + 1).expect("small cache test index");
                write_inventory_message(&root, message_id, message_id);
                commit_archive_tree(&repo, "seed archive");
                assert_eq!(
                    read_archive_inventory(&root).latest_message_id,
                    Some(message_id)
                );
                roots.push(root);
            }

            assert_eq!(
                read_archive_inventory_scan_count(),
                READ_ARCHIVE_INVENTORY_CACHE_CAPACITY + 1
            );
            assert_eq!(
                read_archive_inventory_cache_len(),
                READ_ARCHIVE_INVENTORY_CACHE_CAPACITY,
                "the cache must evict its least-recently-used entry"
            );

            let newest_root = roots.last().expect("newest archive root");
            assert_eq!(
                read_archive_inventory(newest_root).latest_message_id,
                Some(i64::try_from(roots.len()).expect("small cache test length"))
            );
            assert_eq!(
                read_archive_inventory_scan_count(),
                READ_ARCHIVE_INVENTORY_CACHE_CAPACITY + 1,
                "the newest independent root should remain cached"
            );

            let oldest_root = roots.first().expect("oldest archive root");
            assert_eq!(
                read_archive_inventory(oldest_root).latest_message_id,
                Some(1)
            );
            assert_eq!(
                read_archive_inventory_scan_count(),
                READ_ARCHIVE_INVENTORY_CACHE_CAPACITY + 2,
                "reading the evicted root must perform a fresh scan"
            );

            reset_read_archive_inventory_cache();
        }

        #[test]
        fn legacy_tool_error_sets_payload_shape() {
            let err = legacy_tool_error(
                "NOT_FOUND",
                "Project 'x' not found",
                true,
                json!({"entity":"Project","identifier":"x"}),
            );
            assert_eq!(err.code, McpErrorCode::ToolExecutionError);
            assert_eq!(err.message, "Project 'x' not found");
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "NOT_FOUND");
            assert_eq!(data["error"]["message"], "Project 'x' not found");
            assert_eq!(data["error"]["recoverable"], true);
            assert_eq!(data["error"]["data"]["entity"], "Project");
        }

        #[test]
        fn db_error_to_mcp_error_maps_not_found() {
            let err = db_error_to_mcp_error(DbError::not_found("Agent", "BlueLake"));
            assert_eq!(err.code, McpErrorCode::ToolExecutionError);
            assert!(err.message.contains("Agent not found"));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "NOT_FOUND");
            assert_eq!(data["error"]["recoverable"], true);
            assert_eq!(data["error"]["data"]["entity"], "Agent");
            // GH#313: a lookup miss must not wear the storage-failure policy
            // (reads unsafe, edits blocked, "run am doctor health").
            let envelope = &data["error"]["data"]["failure_envelope"];
            assert_eq!(envelope["class"], "request_semantic_error");
            assert_eq!(envelope["policy"]["blocks_edits"], false);
            assert_eq!(envelope["policy"]["safe_to_continue_read_only"], true);
            assert_eq!(envelope["policy"]["repairable"], false);
            assert_eq!(
                data["error"]["data"]["db_error_classification"]["class"],
                "request_semantic_error"
            );
        }

        #[test]
        fn db_error_to_mcp_error_maps_duplicate() {
            let err = db_error_to_mcp_error(DbError::duplicate("Agent", "BlueLake"));
            assert_eq!(err.code, McpErrorCode::ToolExecutionError);
            assert!(err.message.contains("already exists"));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
            assert_eq!(data["error"]["recoverable"], true);
            assert_eq!(data["error"]["data"]["entity"], "Agent");
            assert_eq!(data["error"]["data"]["identifier"], "BlueLake");
        }

        #[test]
        fn parse_attachment_metadata_json_surfaces_malformed_payloads() {
            assert_eq!(
                parse_attachment_metadata_json(""),
                [] as [serde_json::Value; 0]
            );
            assert_eq!(
                parse_attachment_metadata_json("{not-json")[0]["name"],
                MALFORMED_ATTACHMENTS_SENTINEL
            );
        }

        #[test]
        fn parse_recipients_lists_surfaces_malformed_payloads() {
            assert_eq!(parse_recipients_lists(""), ParsedRecipients::default());
            assert_eq!(
                parse_recipients_lists(r#"{"to":"BlueLake"}"#).to,
                vec![MALFORMED_RECIPIENTS_SENTINEL.to_string()]
            );
            assert_eq!(
                parse_recipients_lists("{not-json").to,
                vec![MALFORMED_RECIPIENTS_SENTINEL.to_string()]
            );
        }

        #[test]
        fn db_error_to_mcp_error_maps_invalid_argument() {
            let err =
                db_error_to_mcp_error(DbError::invalid("agent_name", "must be adjective+noun"));
            assert_eq!(err.code, McpErrorCode::ToolExecutionError);
            assert!(err.message.contains("agent_name"));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
            assert_eq!(data["error"]["recoverable"], true);
        }

        #[test]
        fn db_error_to_mcp_error_preserves_bearer_admission_errors() {
            for (field, code) in [
                ("agent_credential_mismatch", "SENDER_TOKEN_MISMATCH"),
                ("agent_credential_unavailable", "SENDER_TOKEN_UNAVAILABLE"),
            ] {
                let err = db_error_to_mcp_error(DbError::invalid(field, "Credential refused."));
                assert_eq!(err.code, McpErrorCode::ToolExecutionError);
                assert_eq!(err.message, "Credential refused.");
                let data = err.data.expect("credential refusal envelope");
                assert_eq!(data["error"]["type"], code);
                assert_eq!(data["error"]["recoverable"], false);
                assert_eq!(data["error"]["data"]["field"], "sender_token");
                assert_eq!(data["error"]["data"]["phase"], "credential_authorization");
            }
        }

        #[test]
        fn db_error_to_mcp_error_preserves_session_admission_errors() {
            let err = db_error_to_mcp_error(DbError::invalid(
                "session_identity_mismatch",
                "The bound agent incarnation changed.",
            ));
            assert_eq!(tool_error_code(&err), Some("SESSION_IDENTITY_MISMATCH"));
            let error = &err.data.as_ref().unwrap()["error"];
            assert_eq!(error["recoverable"], false);
            assert_eq!(error["data"]["phase"], "session_authorization");
        }

        #[test]
        fn db_error_to_mcp_error_preserves_contact_admission_errors() {
            for (field, code) in [
                ("cross_project_contact_blocked", "CONTACT_BLOCKED"),
                ("cross_project_contact_required", "CONTACT_REQUIRED"),
            ] {
                let err = db_error_to_mcp_error(DbError::invalid(field, "No message was sent."));
                assert_eq!(err.code, McpErrorCode::ToolExecutionError);
                assert_eq!(err.message, "No message was sent.");
                let data = err.data.expect("contact refusal envelope");
                assert_eq!(data["error"]["type"], code);
                assert_eq!(data["error"]["recoverable"], true);
                assert_eq!(data["error"]["data"]["phase"], "message_admission");
            }
        }

        #[test]
        fn db_error_to_mcp_error_maps_pool_error() {
            let err = db_error_to_mcp_error(DbError::Pool("timeout".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "DATABASE_POOL_EXHAUSTED");
            assert_eq!(data["error"]["recoverable"], true);
            assert_eq!(
                data["error"]["data"]["db_error_classification"]["class"],
                "pool_exhaustion"
            );
        }

        #[test]
        fn db_error_to_mcp_error_preserves_read_admission_refusal() {
            let detail = "strict query-only pool connection: refusing live read-only FrankenSQLite \
                          open for /private/mail.sqlite3 because durable recovery authority is nonclean \
                          and cannot be fingerprinted without opening the live main inode";
            let err = db_error_to_mcp_error(DbError::Pool(detail.into()));
            let data = err.data.expect("expected error payload");
            let error = &data["error"];
            assert_eq!(error["type"], "DATABASE_ERROR");
            assert_eq!(error["recoverable"], false);
            let message = error["message"].as_str().unwrap();
            assert!(message.contains("am doctor health"));
            assert!(!message.contains("pool settings"));
            assert_eq!(error["data"]["error_detail"], detail);
            let policy = &error["data"]["db_error_classification"];
            assert_eq!(policy["class"], "connection_or_config_error");
            assert_eq!(policy["safe_to_retry"], false);
            assert_eq!(policy["blocks_edits"], true);
        }

        #[test]
        fn live_read_pool_preserves_operator_limits_and_memory_writer() {
            for (size, overflow) in [(Some(6), Some(2)), (Some(3), None), (None, Some(0))] {
                let config = Config {
                    database_url: "sqlite:///mail.sqlite3".into(),
                    database_pool_size: size,
                    database_max_overflow: overflow,
                    ..Config::default()
                };
                let reader = live_read_pool_config(&config);
                let writer = DbPoolConfig::from_config(&config);
                assert_eq!(reader.min_connections, writer.min_connections);
                assert_eq!(reader.max_connections, writer.max_connections);
                assert_eq!(reader.warmup_connections, 0);
                assert!(!reader.run_migrations);
            }

            let memory = Config {
                database_url: "sqlite:///:memory:".into(),
                ..Config::default()
            };
            let reader = live_read_pool_config(&memory);
            let writer = DbPoolConfig::from_config(&memory);
            assert_eq!(reader.min_connections, writer.min_connections);
            assert_eq!(reader.max_connections, writer.max_connections);
            assert_eq!(reader.run_migrations, writer.run_migrations);
            assert_eq!(reader.warmup_connections, writer.warmup_connections);
        }

        #[test]
        fn open_read_db_pool_ignores_unrelated_default_archive_overlap() {
            let _guard = READ_POOL_TEST_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let temp = tempfile::tempdir().expect("tempdir");
            let db_path = temp.path().join("custom.sqlite3");
            let database_url = format!("sqlite:///{}", db_path.display());

            // br-99aih: redirect the *default* storage root into a private
            // tempdir (HOME + XDG_DATA_HOME); an XDG-only override still
            // resolved to the operator's live archive on any host that had run
            // the daemon.
            mcp_agent_mail_core::config::with_isolated_default_storage_root_and_env_overrides_for_test(
                &[("DATABASE_URL", database_url.as_str())],
                |_isolated_default_root| {
                    Config::reset_cached();
                    let storage_root = Config::from_env().storage_root;
                    let project_dir = storage_root.join("projects").join("ahead-project");
                    let agent_dir = project_dir.join("agents").join("Alice");
                    let message_dir = project_dir.join("messages").join("2026").join("04");
                    std::fs::create_dir_all(&agent_dir).expect("create agent dir");
                    std::fs::create_dir_all(&message_dir).expect("create message dir");
                    std::fs::write(
                        project_dir.join("project.json"),
                        r#"{"slug":"ahead-project","human_key":"/ahead-project"}"#,
                    )
                    .expect("write project metadata");
                    std::fs::write(agent_dir.join("profile.json"), "{}")
                        .expect("write agent profile");
                    std::fs::write(
                        message_dir.join("2026-04-01T12-00-00Z__archive-only__7.md"),
                        "---json\n{\"id\":7,\"from\":\"Alice\",\"to\":[],\"subject\":\"Archive only\"}\n---\nbody\n",
                    )
                    .expect("write canonical message");

                    let conn =
                        mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
                            .expect("open db");
                    conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                        .expect("init schema");
                    conn.query_sync(
                        "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'ahead-project', '/ahead-project', 0)",
                        &[],
                    )
                    .expect("insert overlapping project");
                    drop(conn);

                    run_async(|cx| async move {
                        let pool = open_read_db_pool(&cx).expect("open read db pool");
                        assert!(
                            pool.is_none(),
                            "default global archive should not force shared tool read snapshots for an external custom DB"
                        );
                    });
                },
            );
        }

        #[test]
        fn db_error_to_mcp_error_maps_pool_corruption() {
            let err =
                db_error_to_mcp_error(DbError::Pool("database disk image is malformed".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "DATABASE_CORRUPTION");
            assert_eq!(data["error"]["recoverable"], false);
        }

        #[test]
        fn db_error_to_mcp_error_corruption_mapping_is_pure_with_live_pool() {
            let _guard = READ_POOL_TEST_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let temp = tempfile::tempdir().expect("tempdir");
            let db_path = temp.path().join("live.sqlite3");
            let database_url = format!("sqlite:///{}", db_path.display());
            mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("DATABASE_URL", database_url.as_str())],
                || {
                    Config::reset_cached();
                    let _pool = get_db_pool().expect("live pool");

                    let err = db_error_to_mcp_error(DbError::Schema(
                        "database disk image is malformed".into(),
                    ));
                    let data = err.data.expect("expected data payload");
                    assert_eq!(data["error"]["type"], "DATABASE_CORRUPTION");
                    assert_eq!(data["error"]["recoverable"], false);
                },
            );
        }

        #[test]
        fn db_error_to_mcp_error_maps_pool_exhausted() {
            let err = db_error_to_mcp_error(DbError::PoolExhausted {
                message: "all connections in use".into(),
                pool_size: 10,
                max_overflow: 5,
            });
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "DATABASE_POOL_EXHAUSTED");
            assert_eq!(data["error"]["data"]["pool_size"], 10);
            assert_eq!(data["error"]["data"]["max_overflow"], 5);
        }

        #[test]
        fn db_error_to_mcp_error_distinguishes_slow_setup_from_pool_capacity() {
            let detail = "acquire timeout: no connections available; memory connection setup started after 0ms, memory schema 11000ms, total checkout 11001ms";
            for error in [
                DbError::Pool(detail.into()),
                DbError::Sqlite(detail.into()),
                DbError::Schema(detail.into()),
                DbError::PoolExhausted {
                    message: detail.into(),
                    pool_size: 1,
                    max_overflow: 0,
                },
                DbError::RetryBudgetExhausted {
                    operation: "fetch_inbox",
                    attempts: 2,
                    budget: 2,
                    elapsed_ms: 22_002,
                    inner: Box::new(DbError::Pool(detail.into())),
                },
            ] {
                let exhausted = matches!(&error, DbError::RetryBudgetExhausted { .. });
                let err = db_error_to_mcp_error(error);
                let data = err.data.expect("pool timeout");
                assert_eq!(data["error"]["type"], "DATABASE_POOL_EXHAUSTED");
                assert_eq!(data["error"]["recoverable"], true);
                let info = &data["error"]["data"];
                assert_eq!(info["db_error_classification"]["class"], "pool_exhaustion");
                assert!(info["error_detail"].as_str().unwrap().contains(detail));
                assert!(err.message.contains("connection setup"));
                assert!(!err.message.contains("increase pool"));
                if exhausted {
                    assert_eq!(info["retry_exhaustion"]["attempts_made"], 2);
                    assert_eq!(info["retry_exhaustion"]["immediate_retry_useful"], false);
                    let next = &info["failure_envelope"]["retry"]["next_action"];
                    assert!(next.as_str().unwrap().contains("connection setup"));
                }
            }
            let busy = db_error_to_mcp_error(DbError::Pool("QueuePool limit reached".into()));
            assert!(busy.message.contains("increase pool"));
        }

        #[test]
        fn db_error_to_mcp_error_keeps_classified_query_pool_exhaustion() {
            for error in [
                DbError::Sqlite("QueuePool limit reached".into()),
                DbError::Schema("QueuePool limit reached".into()),
            ] {
                let classification = error.classification();
                assert_eq!(
                    classification.class,
                    mcp_agent_mail_db::DbErrorClass::PoolExhaustion
                );
                let data = db_error_to_mcp_error(error)
                    .data
                    .expect("classified pool envelope");
                assert_eq!(data["error"]["type"], "DATABASE_POOL_EXHAUSTED");
                assert_eq!(
                    data["error"]["data"]["db_error_classification"]["class"],
                    "pool_exhaustion"
                );
                assert_eq!(
                    data["error"]["data"]["error_detail"],
                    "QueuePool limit reached"
                );
            }
        }

        #[test]
        fn a_linked_recovery_journal_is_reported_with_its_cure_and_not_as_transient() {
            let refusal = format!(
                "sqlite init stage=archive_recovery_checkpoint failed: \
                 /mail/locked/recovery-state/delivery-cursor.json {}, so writing it would \
                 change that file as well. Stop the server, copy the folder",
                mcp_agent_mail_core::journal_io::LINKED_JOURNAL
            );
            for error in [
                DbError::Sqlite(refusal.clone()),
                DbError::Pool(refusal.clone()),
                DbError::Internal(refusal.clone()),
            ] {
                let error = db_error_to_mcp_error(error);
                assert!(error.message.contains(&refusal), "{}", error.message);
                assert!(!error.message.contains("try again"), "{}", error.message);
                let data = error.data.expect("expected data payload");
                assert_eq!(data["error"]["type"], "DATABASE_ERROR");
                assert_eq!(data["error"]["recoverable"], false);
            }
        }

        #[test]
        fn db_error_to_mcp_error_maps_sqlite() {
            let err = db_error_to_mcp_error(DbError::Sqlite("constraint violation".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "DATABASE_ERROR");
            assert_eq!(data["error"]["recoverable"], true);
        }

        #[test]
        fn db_error_to_mcp_error_maps_sqlite_lock_as_resource_busy() {
            let err = db_error_to_mcp_error(DbError::Sqlite("database is locked".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "RESOURCE_BUSY");
            assert_eq!(data["error"]["recoverable"], true);
        }

        #[test]
        fn db_error_to_mcp_error_maps_fd_exhaustion_as_resource_busy() {
            // D3 (br-bvq1x.4.3): "Freed 0 cached repos" means eviction freed
            // nothing, so the envelope must stop advising a blind retry.
            let err = db_error_to_mcp_error(DbError::Internal(
                "send_message retry failed: Too many open files. Freed 0 cached repos".into(),
            ));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "RESOURCE_BUSY");
            assert_eq!(data["error"]["recoverable"], false);
            assert_eq!(data["error"]["data"]["resource_class"], "file_descriptors");
            assert_eq!(data["error"]["data"]["eviction_freed"], 0);
            let msg = data["error"]["message"].as_str().unwrap();
            assert!(msg.contains("File descriptor limit exhausted"));
            assert!(msg.contains("Do NOT retry"), "non-retry guidance: {msg}");
            let classification = &data["error"]["data"]["db_error_classification"];
            assert_eq!(classification["class"], "fd_exhaustion");
            assert_eq!(classification["safe_to_retry"], true);
            assert_eq!(classification["blocks_edits"], true);
            let fd = &data["error"]["data"]["failure_envelope"]["fd_pressure"];
            assert_eq!(fd["eviction_freed"], 0);
            assert_eq!(fd["immediate_retry_useful"], false);
        }

        #[test]
        fn db_error_to_mcp_error_fd_exhaustion_without_freed_zero_keeps_retry_advice() {
            let err = db_error_to_mcp_error(DbError::Internal(
                "open failed: Too many open files (os error 24)".into(),
            ));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "RESOURCE_BUSY");
            assert_eq!(data["error"]["recoverable"], true);
            assert_eq!(data["error"]["data"]["eviction_freed"], Value::Null);
            let msg = data["error"]["message"].as_str().unwrap();
            assert!(msg.contains("then retry"), "retry advice retained: {msg}");
        }

        #[test]
        fn db_error_to_mcp_error_does_not_map_bad_fd_as_exhaustion() {
            let err = db_error_to_mcp_error(DbError::Internal("bad file descriptor".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "UNHANDLED_EXCEPTION");
            assert_eq!(data["error"]["recoverable"], false);
        }

        #[test]
        fn db_error_to_mcp_error_maps_schema() {
            let err = db_error_to_mcp_error(DbError::Schema("no such table: messages".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "DATABASE_ERROR");
            assert_eq!(
                data["error"]["data"]["db_error_classification"]["class"],
                "schema_drift_or_missing_tables"
            );
            assert_eq!(
                data["error"]["data"]["db_error_classification"]["recommended_command"],
                "am doctor check --json"
            );
        }

        #[test]
        fn db_error_to_mcp_error_keeps_raw_schema_corruption_as_schema_drift() {
            let err = db_error_to_mcp_error(DbError::Schema(
                "malformed database schema (idx_agent_links_pair_unique) - invalid rootpage (11)"
                    .into(),
            ));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "DATABASE_ERROR");
            assert_eq!(data["error"]["recoverable"], true);
            assert_eq!(
                data["error"]["data"]["db_error_classification"]["class"],
                "schema_drift_or_missing_tables"
            );
        }

        #[test]
        fn db_error_to_mcp_error_maps_schema_corruption() {
            let err =
                db_error_to_mcp_error(DbError::Schema("database disk image is malformed".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "DATABASE_CORRUPTION");
            assert_eq!(data["error"]["recoverable"], false);
        }

        #[test]
        fn db_error_to_mcp_error_records_corruption_class_metric() {
            // A5 (br-bvq1x.1.5): the surfacing chokepoint must feed the
            // corruption-class counter. Use a delta (>= before + 1) so the
            // assertion is correct even under concurrent test execution that
            // shares the process-global metrics singleton.
            let counter = &mcp_agent_mail_core::global_metrics()
                .corruption
                .class_main_db_btree_corruption_total;
            let before = counter.load();
            let _ =
                db_error_to_mcp_error(DbError::Sqlite("database disk image is malformed".into()));
            assert!(
                counter.load() > before,
                "main_db_btree_corruption counter should increment on a classified corruption error"
            );
        }

        #[test]
        fn db_error_to_mcp_error_preserves_wal_certificate_authority() {
            let diagnostic = "WAL file is corrupt: parallel WAL certificate suffix does not start at a record boundary";
            for error in [
                DbError::Sqlite(diagnostic.into()),
                DbError::Schema(diagnostic.into()),
                DbError::Pool(diagnostic.into()),
                DbError::Internal(format!("internal error: {diagnostic}")),
                DbError::IntegrityCorruption {
                    message: "integrity probe failed".into(),
                    details: vec![diagnostic.into()],
                },
            ] {
                let err = db_error_to_mcp_error(error);
                let data = err.data.expect("expected data payload");
                assert_eq!(data["error"]["type"], "DATABASE_ERROR");
                assert_eq!(data["error"]["recoverable"], false);
                let classification = &data["error"]["data"]["db_error_classification"];
                assert_eq!(classification["class"], "wal_certificate_corruption");
                assert_eq!(classification["repairable"], false);
                assert_eq!(classification["safe_to_retry"], false);
                assert_eq!(classification["safe_to_continue_read_only"], false);
                assert_eq!(classification["blocks_edits"], true);
                let message = data["error"]["message"].as_str().unwrap();
                assert!(
                    message.contains(mcp_agent_mail_db::error::WAL_CERTIFICATE_RECOVERY_GUIDANCE)
                );
                assert!(!message.contains("consider restoring from backup"));
                assert!(!message.contains("Run 'am doctor repair'"));
                assert!(data["error"]["data"]["failure_envelope"].is_object());
            }
        }

        #[test]
        fn db_error_to_mcp_error_keeps_fts_integrity_repairable() {
            let err = db_error_to_mcp_error(DbError::IntegrityCorruption {
                message: "integrity failed".into(),
                details: vec!["fts5 search index malformed".into()],
            });
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "DATABASE_ERROR");
            assert_eq!(data["error"]["recoverable"], true);
            let classification = &data["error"]["data"]["db_error_classification"];
            assert_eq!(classification["class"], "fts_index_corruption");
            assert_eq!(classification["safe_to_continue_read_only"], true);
            assert_eq!(classification["blocks_edits"], false);
        }

        #[test]
        fn db_error_to_mcp_error_maps_serialization() {
            let err = db_error_to_mcp_error(DbError::Serialization("invalid JSON".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "TYPE_ERROR");
            assert!(
                data["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("type mismatch")
            );
        }

        #[test]
        fn type_error_hint_unexpected_keyword() {
            let err = db_error_to_mcp_error(DbError::Serialization(
                "foo() got an unexpected keyword argument 'bar'".into(),
            ));
            let data = err.data.expect("expected data payload");
            let msg = data["error"]["message"].as_str().unwrap();
            assert!(
                msg.ends_with("Check parameter names for typos."),
                "expected typo hint, got: {msg}"
            );
        }

        #[test]
        fn type_error_hint_missing_required() {
            let err = db_error_to_mcp_error(DbError::Serialization(
                "missing 1 required positional argument: 'x'".into(),
            ));
            let data = err.data.expect("expected data payload");
            let msg = data["error"]["message"].as_str().unwrap();
            assert!(
                msg.ends_with("Ensure all required parameters are provided."),
                "expected required-params hint, got: {msg}"
            );
        }

        #[test]
        fn type_error_hint_nonetype() {
            let err = db_error_to_mcp_error(DbError::Serialization(
                "unsupported operand type(s) for +: 'NoneType' and 'int'".into(),
            ));
            let data = err.data.expect("expected data payload");
            let msg = data["error"]["message"].as_str().unwrap();
            assert!(
                msg.ends_with("A required value was None/null."),
                "expected NoneType hint, got: {msg}"
            );
        }

        #[test]
        fn type_error_no_hint_generic() {
            let err = db_error_to_mcp_error(DbError::Serialization("invalid JSON".into()));
            let data = err.data.expect("expected data payload");
            let msg = data["error"]["message"].as_str().unwrap();
            assert_eq!(msg, "Argument type mismatch: invalid JSON.");
        }

        #[test]
        fn db_error_to_mcp_error_maps_resource_busy() {
            let err = db_error_to_mcp_error(DbError::ResourceBusy("SQLITE_BUSY".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "RESOURCE_BUSY");
            assert_eq!(data["error"]["recoverable"], true);
        }

        #[test]
        fn db_error_to_mcp_error_includes_structured_failure_envelope() {
            let err = db_error_to_mcp_error(DbError::ResourceBusy("database is locked".into()));
            let data = err.data.expect("expected data payload");
            let envelope = &data["error"]["data"]["failure_envelope"];
            assert_eq!(
                envelope["schema_version"],
                mcp_agent_mail_db::DB_FAILURE_ENVELOPE_SCHEMA_VERSION
            );
            assert_eq!(envelope["class"], "busy_retryable");
            assert_eq!(envelope["severity"], "P2");
            assert_eq!(envelope["error_code"], "RESOURCE_BUSY");
            assert_eq!(envelope["policy"]["safe_to_retry"], true);
            assert_eq!(envelope["policy"]["blocks_edits"], true);
            assert_eq!(envelope["wal_mode"]["status"], "not_collected");
            assert_eq!(
                envelope["frankensqlite_probe"]["status"],
                "classified_from_error"
            );
            assert!(envelope["process"]["pid"].as_u64().is_some());
            assert!(envelope["sidecars"]["wal"].get("exists").is_some());
            assert_eq!(
                data["error"]["data"]["db_error_classification"]["class"],
                envelope["class"]
            );
        }

        #[test]
        fn db_error_to_mcp_error_maps_mailbox_owner_resource_busy_with_actionable_detail() {
            let detail = "mailbox activity lock is busy for storage root /tmp/mailbox \
                (exclusive lock /tmp/mailbox/.mailbox.activity.lock): another Agent Mail runtime \
                is already active; owner hint: pid=17 mode=exclusive";
            let err = db_error_to_mcp_error(DbError::ResourceBusy(detail.into()));
            let data = err.data.expect("expected data payload");
            let message = data["error"]["message"].as_str().unwrap();
            assert_eq!(data["error"]["type"], "RESOURCE_BUSY");
            assert!(message.contains("Route this operation through that server"));
            assert!(message.contains("mailbox activity lock is busy"));
            assert!(message.contains("pid=17"));
        }

        #[test]
        fn db_error_to_mcp_error_maps_circuit_breaker() {
            let err = db_error_to_mcp_error(DbError::CircuitBreakerOpen {
                message: "sustained failures".into(),
                failures: 5,
                reset_after_secs: 30.0,
            });
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "RESOURCE_BUSY");
            assert_eq!(data["error"]["data"]["failures"], 5);
            assert!(data["error"]["message"].as_str().unwrap().contains("30"));
        }

        #[test]
        fn db_error_to_mcp_error_maps_integrity_corruption() {
            let err = db_error_to_mcp_error(DbError::IntegrityCorruption {
                message: "page checksum mismatch".into(),
                details: vec!["page 42".into(), "page 99".into()],
            });
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "DATABASE_CORRUPTION");
            assert_eq!(data["error"]["recoverable"], false);
            assert_eq!(
                data["error"]["data"]["corruption_details"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        }

        #[test]
        fn db_error_to_mcp_error_maps_internal() {
            let err = db_error_to_mcp_error(DbError::Internal("unexpected state".into()));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "UNHANDLED_EXCEPTION");
            assert_eq!(data["error"]["recoverable"], false);
        }

        #[test]
        fn db_error_to_mcp_error_maps_post_commit_visibility_probe_as_resource_busy() {
            let err = db_error_to_mcp_error(DbError::Internal(
                "agent row not visible after commit for 1:BlueLake".into(),
            ));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "RESOURCE_BUSY");
            assert_eq!(data["error"]["recoverable"], true);
        }

        #[test]
        fn db_error_to_mcp_error_maps_post_commit_recipient_visibility_probe_as_resource_busy() {
            let err = db_error_to_mcp_error(DbError::Internal(
                "message recipient rows not visible after commit for message_id=42: expected=1 actual=0".into(),
            ));
            let data = err.data.expect("expected data payload");
            assert_eq!(data["error"]["type"], "RESOURCE_BUSY");
            assert_eq!(data["error"]["recoverable"], true);
        }

        // -------------------------------------------------------------------
        // similarity_score
        // -------------------------------------------------------------------

        #[test]
        fn similarity_identical_strings() {
            let score = similarity_score("hello", "hello");
            assert!((score - 1.0).abs() < f64::EPSILON);
        }

        #[test]
        fn similarity_empty_strings() {
            let score = similarity_score("", "");
            assert!((score - 1.0).abs() < f64::EPSILON);
        }

        #[test]
        fn similarity_one_empty() {
            let score = similarity_score("hello", "");
            assert!((score - 0.0).abs() < f64::EPSILON);
        }

        #[test]
        fn similarity_case_insensitive() {
            let score = similarity_score("Hello", "hello");
            assert!((score - 1.0).abs() < f64::EPSILON);
        }

        #[test]
        fn similarity_similar_strings() {
            let score = similarity_score("myproject", "my-project");
            // Should be reasonably high (> 0.8)
            assert!(score > 0.8);
        }

        #[test]
        fn similarity_dissimilar_strings() {
            let score = similarity_score("abcdef", "xyz123");
            assert!(score < 0.3);
        }

        #[test]
        fn similarity_partial_overlap() {
            let score = similarity_score("backend", "backend-api");
            // Should be moderately high
            assert!(score > 0.6);
        }

        #[test]
        fn similarity_is_symmetric() {
            let s1 = similarity_score("project-a", "project-b");
            let s2 = similarity_score("project-b", "project-a");
            assert!((s1 - s2).abs() < f64::EPSILON);
        }

        // -------------------------------------------------------------------
        // placeholder detection
        // -------------------------------------------------------------------

        #[test]
        fn placeholder_your_project_detected() {
            for pattern in PLACEHOLDER_PATTERNS {
                let upper = pattern.to_string();
                // Direct match
                assert!(
                    upper.to_ascii_uppercase().contains(pattern)
                        || upper.to_ascii_uppercase() == *pattern,
                    "pattern {pattern} should match itself"
                );
            }
        }

        #[test]
        fn placeholder_case_insensitive() {
            let identifier = "your_project";
            let upper = identifier.to_ascii_uppercase();
            assert!(
                PLACEHOLDER_PATTERNS
                    .iter()
                    .any(|p| upper.contains(p) || upper == *p),
                "your_project should match YOUR_PROJECT pattern"
            );
        }

        #[test]
        fn placeholder_substring_match() {
            let identifier = "prefix_YOUR_PROJECT_suffix";
            let upper = identifier.to_ascii_uppercase();
            assert!(
                PLACEHOLDER_PATTERNS
                    .iter()
                    .any(|p| upper.contains(p) || upper == *p),
                "should detect YOUR_PROJECT as substring"
            );
        }

        #[test]
        fn placeholder_real_path_not_detected() {
            let real_paths = [
                "/data/projects/backend",
                "my-cool-project",
                "data-projects-api",
            ];
            for path in real_paths {
                let upper = path.to_ascii_uppercase();
                assert!(
                    !PLACEHOLDER_PATTERNS
                        .iter()
                        .any(|p| upper.contains(p) || upper == *p),
                    "real path '{path}' should not be flagged as placeholder"
                );
            }
        }

        // -------------------------------------------------------------------
        // agent placeholder detection
        // -------------------------------------------------------------------

        #[test]
        fn agent_placeholder_your_agent_detected() {
            for pattern in AGENT_PLACEHOLDER_PATTERNS {
                let upper = pattern.to_ascii_uppercase();
                assert!(
                    upper.contains(pattern) || upper == *pattern,
                    "pattern {pattern} should match itself"
                );
            }
        }

        #[test]
        fn agent_placeholder_case_insensitive() {
            let name = "your_agent";
            let upper = name.to_ascii_uppercase();
            assert!(
                AGENT_PLACEHOLDER_PATTERNS
                    .iter()
                    .any(|p| upper.contains(p) || upper == *p),
                "your_agent should match YOUR_AGENT pattern"
            );
        }

        #[test]
        fn agent_placeholder_real_names_not_detected() {
            let real_names = ["BlueLake", "GreenCastle", "RedFox"];
            for name in real_names {
                let upper = name.to_ascii_uppercase();
                assert!(
                    !AGENT_PLACEHOLDER_PATTERNS
                        .iter()
                        .any(|p| upper.contains(p) || upper == *p),
                    "real name '{name}' should not be flagged as placeholder"
                );
            }
        }

        #[test]
        fn agent_placeholder_patterns_match_python() {
            // Python's exact 7 patterns
            let expected = [
                "YOUR_AGENT",
                "YOUR_AGENT_NAME",
                "AGENT_NAME",
                "PLACEHOLDER",
                "<AGENT>",
                "{AGENT}",
                "$AGENT",
            ];
            assert_eq!(AGENT_PLACEHOLDER_PATTERNS.len(), expected.len());
            for (i, p) in AGENT_PLACEHOLDER_PATTERNS.iter().enumerate() {
                assert_eq!(*p, expected[i], "pattern at index {i} differs");
            }
        }
    }
}

/// Returns true when two glob/literal patterns overlap under Agent Mail semantics.
#[must_use]
pub fn patterns_overlap(left: &str, right: &str) -> bool {
    let left = mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(left);
    let right = mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(right);
    left.overlaps(&right)
}

/// Tool cluster identifiers for grouping and RBAC
pub mod clusters {
    pub const INFRASTRUCTURE: &str = "infrastructure";
    pub const IDENTITY: &str = "identity";
    pub const MESSAGING: &str = "messaging";
    pub const CONTACT: &str = "contact";
    pub const FILE_RESERVATIONS: &str = "file_reservations";
    pub const SEARCH: &str = "search";
    pub const WORKFLOW_MACROS: &str = "workflow_macros";
    pub const PRODUCT_BUS: &str = "product_bus";
    pub const BUILD_SLOTS: &str = "build_slots";
}

/// Canonical classification of an exposed tool.
///
/// Filtering, instrumentation and directory placement share this descriptor.
/// The directory's richer usage guidance remains alongside its resource.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub cluster: &'static str,
    pub directory_section: &'static str,
    pub metadata: metrics::ToolMeta,
}

macro_rules! define_tool_specs {
    ($($cluster:ident => $section:literal {
        $($name:literal => ([$($capability:literal),* $(,)?], $complexity:literal)),+ $(,)?
    })+) => {
        /// The complete tool inventory and its machine-readable classification.
        pub const TOOL_SPECS: &[ToolSpec] = &[
            $($(ToolSpec {
                name: $name,
                cluster: clusters::$cluster,
                directory_section: $section,
                metadata: metrics::ToolMeta {
                    capabilities: &[$($capability),*],
                    complexity: $complexity,
                },
            },)+)+
        ];

        /// Tool name → cluster mapping used for filtering and instrumentation.
        pub const TOOL_CLUSTER_MAP: &[(&str, &str)] = &[
            $($(($name, clusters::$cluster),)+)+
        ];

        pub(crate) const TOOL_METADATA: &[(&str, metrics::ToolMeta)] = &[
            $($(($name, metrics::ToolMeta {
                capabilities: &[$($capability),*],
                complexity: $complexity,
            }),)+)+
        ];
    };
}

// Keep the established instrumentation order: metric indexes are shared by
// counters, latency histograms and the instrumented tool handlers.
define_tool_specs! {
    INFRASTRUCTURE => "Infrastructure & Workspace Setup" {
        "health_check" => (["infrastructure"], "low"),
        "ensure_project" => (["infrastructure", "storage"], "low"),
        "install_precommit_guard" => (["infrastructure", "repository"], "medium"),
        "uninstall_precommit_guard" => (["infrastructure", "repository"], "medium"),
    }
    IDENTITY => "Identity & Directory" {
        "register_agent" => (["identity"], "medium"),
        "create_agent_identity" => (["identity"], "medium"),
        "rotate_agent_token" => (["identity", "write"], "medium"),
        "revoke_agent_token" => (["identity", "write"], "medium"),
        "retire_agent" => (["identity", "write"], "medium"),
        "unretire_agent" => (["identity", "write"], "medium"),
        "deregister_agent" => (["identity", "write"], "medium"),
        "whois" => (["audit", "identity"], "medium"),
        "resolve_pane_identity" => (["identity"], "low"),
        "cleanup_pane_identities" => (["identity"], "low"),
        "list_agents" => (["audit", "identity"], "medium"),
    }
    MESSAGING => "Messaging Lifecycle" {
        "send_message" => (["messaging", "write"], "medium"),
        "reply_message" => (["messaging", "write"], "medium"),
        "fetch_inbox" => (["messaging", "read"], "medium"),
        "fetch_topic" => (["messaging", "read"], "medium"),
        "fetch_inbox_events" => (["messaging", "read"], "medium"),
        "mark_message_read" => (["messaging", "read"], "medium"),
        "mark_all_read" => (["messaging", "write"], "medium"),
        "acknowledge_message" => (["ack", "messaging"], "medium"),
        "get_message_delivery_receipt" => (["messaging", "read"], "low"),
    }
    CONTACT => "Contact Governance" {
        "request_contact" => (["contact"], "medium"),
        "respond_contact" => (["contact"], "medium"),
        "list_contacts" => (["audit", "contact"], "medium"),
        "set_contact_policy" => (["configure", "contact"], "medium"),
    }
    FILE_RESERVATIONS => "File Reservations & Workspace Guardrails" {
        "check_file_reservation_conflicts" => (["audit", "file_reservations", "read", "repository"], "medium"),
        "file_reservation_paths" => (["file_reservations", "repository"], "medium"),
        "release_file_reservations" => (["file_reservations"], "medium"),
        "renew_file_reservations" => (["file_reservations"], "medium"),
        "force_release_file_reservation" => (["file_reservations", "repository"], "medium"),
    }
    SEARCH => "Search & Summaries" {
        "search_messages" => (["search"], "medium"),
        "summarize_thread" => (["search", "summarization"], "medium"),
    }
    WORKFLOW_MACROS => "Workflow Macros" {
        "macro_start_session" => (["file_reservations", "identity", "messaging", "workflow"], "medium"),
        "macro_prepare_thread" => (["messaging", "summarization", "workflow"], "medium"),
        "macro_file_reservation_cycle" => (["file_reservations", "repository", "workflow"], "medium"),
        "macro_contact_handshake" => (["contact", "messaging", "workflow"], "medium"),
    }
    PRODUCT_BUS => "Product Bus" {
        "ensure_product" => (["product"], "medium"),
        "products_link" => (["product"], "medium"),
        "search_messages_product" => (["search"], "medium"),
        "fetch_inbox_product" => (["messaging", "read"], "medium"),
        "summarize_thread_product" => (["search", "summarization"], "medium"),
    }
    BUILD_SLOTS => "Build Slots" {
        "acquire_build_slot" => (["build"], "medium"),
        "renew_build_slot" => (["build"], "medium"),
        "release_build_slot" => (["build"], "medium"),
    }
}

/// Look up the shared descriptor for a registered tool.
#[must_use]
pub fn tool_spec(tool_name: &str) -> Option<&'static ToolSpec> {
    TOOL_SPECS.iter().find(|spec| spec.name == tool_name)
}

#[must_use]
pub fn tool_cluster(tool_name: &str) -> Option<&'static str> {
    tool_spec(tool_name).map(|spec| spec.cluster)
}

/// Shared harness for unit tests that drive tools against a private mailbox.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Bare `FastMCP` routers return the handler's message on rejection. The
    /// server's `InstrumentedTool` also serializes the structured error data.
    /// Replay only rejected, read-only searches through their generated
    /// handler to check both the router's text and the underlying envelope.
    pub async fn search_refusal(
        tool: &impl fastmcp::ToolHandler,
        ctx: &fastmcp::McpContext,
        arguments: serde_json::Value,
        router_text: &str,
    ) -> serde_json::Value {
        let fastmcp_core::Outcome::Err(error) = tool.call_async(ctx, arguments).await else {
            panic!("rejected search must also fail at the handler boundary");
        };
        assert_eq!(error.message, router_text);
        assert_eq!(error.code, fastmcp::McpErrorCode::ToolExecutionError);
        error.data.expect("structured search error")
    }

    /// Paths of the private mailbox a test runs against.
    pub struct IsolatedMailbox {
        /// SQLite file named by `DATABASE_URL`.
        pub database_path: PathBuf,
        /// `DATABASE_URL` pointing at `database_path`.
        pub database_url: String,
        /// `STORAGE_ROOT` (git archive), created before `f` runs.
        pub storage_root: PathBuf,
    }

    #[derive(Debug)]
    struct ArchiveDrain {
        wbq: mcp_agent_mail_storage::WbqFlushOutcome,
        drained: bool,
        stopped: bool,
        lag: mcp_agent_mail_storage::ArchiveLagSnapshot,
    }

    impl ArchiveDrain {
        fn quiescent(&self) -> bool {
            matches!(
                self.wbq,
                mcp_agent_mail_storage::WbqFlushOutcome::Drained
                    | mcp_agent_mail_storage::WbqFlushOutcome::PersistenceFailed
                    | mcp_agent_mail_storage::WbqFlushOutcome::NoQueue
            ) && self.drained
                && self.stopped
        }
    }

    fn drain_archive_writes() -> ArchiveDrain {
        let wbq = mcp_agent_mail_storage::wbq_flush_status();
        let drained = mcp_agent_mail_storage::archive_backlog_flush_blocking(
            std::time::Duration::from_secs(10),
        );
        let stopped =
            mcp_agent_mail_storage::archive_backlog_shutdown(std::time::Duration::from_secs(10));
        // Both archive queues can enqueue commits. The retry worker must be
        // stopped before this final flush and before its tempdir disappears.
        mcp_agent_mail_storage::flush_async_commits();
        ArchiveDrain {
            wbq,
            drained,
            stopped,
            lag: mcp_agent_mail_storage::archive_lag_snapshot(),
        }
    }

    /// Initialize the real private mailbox before a tight checkout-outage probe.
    /// Cold migrations use the normal startup budget; the caller's separately
    /// keyed one-slot pool retains its configured timeout. No setup connection
    /// or alternate setup pool remains available to service the faulted call.
    pub async fn prepare_mailbox_before_outage(cx: &asupersync::Cx) {
        let mut config = mcp_agent_mail_db::DbPoolConfig::from_env();
        config.acquire_timeout_ms = mcp_agent_mail_db::DbPoolConfig::default().acquire_timeout_ms;
        let pool =
            mcp_agent_mail_db::get_or_create_pool(&config).expect("private mailbox setup pool");
        let connection = pool
            .acquire(cx)
            .await
            .into_result()
            .expect("initialize private mailbox before checkout outage");
        drop(connection);
        drop(pool);
    }

    /// Run `f` with `DATABASE_URL` and `STORAGE_ROOT` pointed at a fresh
    /// tempdir (plus `extra_overrides`), serialized by `lock`.
    ///
    /// The write-back/retry queues and async commit coalescer are process-global.
    /// If a test's archive writes are still queued when its tempdir is removed,
    /// they fail with ENOENT after retries and set the sticky durability flag.
    /// Every later `send_message` in the same test binary then refuses with
    /// `DURABILITY_DEGRADED`, far from the test that caused it. This harness
    /// drains the queues and stops the retry generation before the tempdir is
    /// removed, and fails the test that degraded durability instead of an
    /// unrelated later one. A new mailbox explicitly recovers its generation;
    /// active-owner protection is never bypassed to switch test roots.
    pub fn with_isolated_mailbox<T>(
        lock: &Mutex<()>,
        label: &str,
        extra_overrides: &[(&str, &str)],
        f: impl FnOnce(&IsolatedMailbox) -> T,
    ) -> T {
        let _lock = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let temp = tempfile::tempdir().expect("isolated mailbox tempdir");
        let storage_root = temp.path().join("storage-root");
        std::fs::create_dir_all(&storage_root).expect("isolated mailbox storage root");
        let database_path = temp.path().join("storage.sqlite3");
        let database_url = mcp_agent_mail_core::disk::sqlite_url_from_path(&database_path);
        let mailbox = IsolatedMailbox {
            database_path,
            database_url,
            storage_root,
        };
        let storage_root_text = mailbox
            .storage_root
            .to_str()
            .expect("isolated mailbox storage root is UTF-8");
        let mut overrides = vec![
            ("DATABASE_URL", mailbox.database_url.as_str()),
            ("STORAGE_ROOT", storage_root_text),
        ];
        overrides.extend_from_slice(extra_overrides);

        let (result, stats, degraded, before, after) =
            mcp_agent_mail_core::config::with_process_env_overrides_for_test(&overrides, || {
                // Settle whatever an earlier test (possibly from a module that
                // does not use this harness) left queued, so any degradation
                // seen below belongs to this test. This runs under the global
                // env-override serializer: each module passes its own `lock`,
                // so clearing the flag before taking the serializer could wipe
                // a degradation another module's running test just caused.
                mcp_agent_mail_storage::wbq_start();
                let before = drain_archive_writes();
                mcp_agent_mail_storage::clear_durability_degraded();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    assert!(
                        before.quiescent(),
                        "{label} could not settle the previous archive generation: {before:?}"
                    );
                    mcp_agent_mail_storage::archive_backlog_recover(
                        &mcp_agent_mail_core::Config::get(),
                    );
                    f(&mailbox)
                }));
                let after = drain_archive_writes();
                let stats = mcp_agent_mail_storage::wbq_stats();
                let degraded = mcp_agent_mail_storage::durability_degraded();
                mcp_agent_mail_storage::clear_durability_degraded();
                (result, stats, degraded, before, after)
            });
        mcp_agent_mail_core::Config::reset_cached();
        let cleanup_succeeded = after.quiescent()
            && !degraded
            && after.lag.dropped_total == before.lag.dropped_total
            && after.lag.dead_lettered_total == before.lag.dead_lettered_total;
        if cleanup_succeeded {
            drop(temp);
        } else {
            let retained = temp.keep();
            eprintln!(
                "{label}: retained mailbox {} because archive cleanup failed or was incomplete: {after:?}",
                retained.display()
            );
        }

        match result {
            Ok(value) => {
                assert!(
                    !degraded,
                    "{label} test degraded WBQ durability (its own archive writes failed): {stats:?}"
                );
                assert!(
                    after.quiescent(),
                    "{label} test left archive work pending or running: {after:?}"
                );
                assert_eq!(
                    (after.lag.dropped_total, after.lag.dead_lettered_total),
                    (before.lag.dropped_total, before.lag.dead_lettered_total),
                    "{label} test lost archive retry work (dropped, dead-lettered): {after:?}"
                );
                value
            }
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    #[test]
    fn isolated_mailbox_settles_retry_workers_on_return_and_unwind() {
        static LOCK: Mutex<()> = Mutex::new(());
        let signals = tempfile::tempdir().expect("fixture lifecycle signals");
        let overrides = [
            ("NOTIFICATIONS_ENABLED", "1"),
            ("NOTIFICATIONS_DEBOUNCE_MS", "0"),
            (
                "NOTIFICATIONS_SIGNALS_DIR",
                signals.path().to_str().unwrap(),
            ),
        ];
        for (agent, should_panic) in [("BlueLake", false), ("RedFox", true), ("GreenStone", false)]
        {
            let result = std::panic::catch_unwind(|| {
                with_isolated_mailbox(&LOCK, "retry worker lifecycle", &overrides, |_| {
                    let config = mcp_agent_mail_core::Config::get();
                    let queued = mcp_agent_mail_storage::archive_backlog_push(
                        mcp_agent_mail_storage::WriteOp::NotificationSignal {
                            config,
                            project_slug: "fixture-lifecycle".to_string(),
                            agent_name: agent.to_string(),
                            metadata: None,
                        },
                    );
                    assert_eq!(queued, mcp_agent_mail_storage::ArchiveBacklogPush::Queued);
                    assert!(!should_panic, "expected fixture unwind");
                });
            });
            if should_panic {
                let panic = result.expect_err("fixture must preserve the original panic");
                assert_eq!(
                    panic.downcast_ref::<&str>(),
                    Some(&"expected fixture unwind")
                );
            } else {
                result.expect("each new mailbox must own and drain its retry generation");
            }
            assert!(
                signals
                    .path()
                    .join(format!("projects/fixture-lifecycle/agents/{agent}.signal"))
                    .is_file(),
                "cleanup must materialize queued work even while unwinding"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- tool_cluster tests --

    #[test]
    fn tool_cluster_known_tools() {
        assert_eq!(tool_cluster("health_check"), Some(clusters::INFRASTRUCTURE));
        assert_eq!(tool_cluster("register_agent"), Some(clusters::IDENTITY));
        assert_eq!(
            tool_cluster("resolve_pane_identity"),
            Some(clusters::IDENTITY)
        );
        assert_eq!(
            tool_cluster("cleanup_pane_identities"),
            Some(clusters::IDENTITY)
        );
        assert_eq!(tool_cluster("send_message"), Some(clusters::MESSAGING));
        assert_eq!(tool_cluster("request_contact"), Some(clusters::CONTACT));
        assert_eq!(
            tool_cluster("check_file_reservation_conflicts"),
            Some(clusters::FILE_RESERVATIONS)
        );
        assert_eq!(
            tool_cluster("file_reservation_paths"),
            Some(clusters::FILE_RESERVATIONS)
        );
        assert_eq!(tool_cluster("search_messages"), Some(clusters::SEARCH));
        assert_eq!(
            tool_cluster("macro_start_session"),
            Some(clusters::WORKFLOW_MACROS)
        );
        assert_eq!(tool_cluster("ensure_product"), Some(clusters::PRODUCT_BUS));
        assert_eq!(
            tool_cluster("acquire_build_slot"),
            Some(clusters::BUILD_SLOTS)
        );
    }

    #[test]
    fn tool_cluster_unknown_tool_returns_none() {
        assert_eq!(tool_cluster("nonexistent_tool"), None);
        assert_eq!(tool_cluster(""), None);
        assert_eq!(tool_cluster("HEALTH_CHECK"), None); // case-sensitive
    }

    #[test]
    fn tool_cluster_all_entries_resolve() {
        for (name, cluster) in TOOL_CLUSTER_MAP {
            assert_eq!(
                tool_cluster(name),
                Some(*cluster),
                "tool_cluster({name}) should match TOOL_CLUSTER_MAP"
            );
        }
    }

    #[test]
    fn tool_specs_have_unique_complete_classifications() {
        let mut names = std::collections::BTreeSet::new();
        let mut sections = std::collections::BTreeMap::new();
        for spec in TOOL_SPECS {
            assert!(names.insert(spec.name), "duplicate tool: {}", spec.name);
            assert!(!spec.metadata.capabilities.is_empty(), "{}", spec.name);
            assert!(
                matches!(spec.metadata.complexity, "low" | "medium" | "high"),
                "{} has invalid complexity",
                spec.name
            );
            if let Some(section) = sections.insert(spec.cluster, spec.directory_section) {
                assert_eq!(section, spec.directory_section, "{}", spec.cluster);
            }
        }
        assert_eq!(names.len(), 47);
        assert_eq!(sections.len(), 9);
        assert_eq!(TOOL_CLUSTER_MAP.len(), names.len());
        assert_eq!(metrics::TOOL_META_MAP.len(), names.len());
    }

    // -- patterns_overlap tests --

    #[test]
    fn patterns_overlap_identical() {
        assert!(patterns_overlap("src/*.rs", "src/*.rs"));
    }

    #[test]
    fn patterns_overlap_literal_match() {
        assert!(patterns_overlap("README.md", "README.md"));
    }

    #[test]
    fn patterns_overlap_disjoint() {
        assert!(!patterns_overlap("src/*.rs", "tests/*.py"));
    }

    #[test]
    fn patterns_overlap_glob_subsumes() {
        assert!(patterns_overlap("src/**", "src/main.rs"));
    }

    #[test]
    fn patterns_overlap_star_overlap() {
        assert!(patterns_overlap("*.rs", "lib.rs"));
    }

    #[test]
    fn patterns_overlap_empty_patterns() {
        // An empty pattern normalizes to the root directory, which overlaps with everything
        assert!(patterns_overlap("", "src/main.rs"));
    }

    // -- error refusal classifier tests (br-315wc) --

    #[test]
    fn client_refusal_codes_classify_as_rejections() {
        for code in [
            "INVALID_ARGUMENT",
            "INVALID_LIMIT",
            "NOT_FOUND",
            "RECIPIENT_NOT_FOUND",
            "AGENT_NOT_FOUND",
            "IDENTITY_NOT_FOUND",
            "MISSING_FIELD",
            "EMPTY_PATHS",
            "CONTACT_REQUIRED",
            "CONTACT_BLOCKED",
            "CROSS_PROJECT_RECIPIENT",
            "BROADCAST_DISABLED",
            "FEATURE_DISABLED",
            "WORKTREES_DISABLED",
            "FILE_RESERVATION_CONFLICT",
            "IDEMPOTENCY_KEY_CONFLICT",
            "CURSOR_EXPIRED",
            "CURSOR_AHEAD",
            "SENDER_TOKEN_REQUIRED",
            "SENDER_TOKEN_MISMATCH",
            "PROOF_REQUIRED",
            "PROOF_EXPIRED",
            "PROOF_BAD_SIGNATURE",
        ] {
            assert!(
                tool_error_is_client_refusal(code),
                "{code} must classify as a client refusal"
            );
        }
    }

    #[test]
    fn server_fault_codes_stay_errors() {
        for code in [
            "DATABASE_ERROR",
            "DATABASE_CORRUPTION",
            "DATABASE_POOL_EXHAUSTED",
            "RESOURCE_BUSY",
            "ARCHIVE_ERROR",
            "DISK_FULL",
            "DURABILITY_DEGRADED",
            "UNHANDLED_EXCEPTION",
            "SNAPSHOT_TIMEOUT",
            "PROOF_NONCE_STORE_UNAVAILABLE",
            "SENDER_TOKEN_UNAVAILABLE",
            // Unknown/unparsable codes fail toward visibility.
            "SOME_FUTURE_CODE",
            "",
        ] {
            assert!(
                !tool_error_is_client_refusal(code),
                "{code} must stay classified as a server error"
            );
        }
    }

    #[test]
    fn tool_error_code_extracts_legacy_payload_type() {
        let err = tool_util::legacy_tool_error(
            "CONTACT_REQUIRED",
            "Contact required",
            true,
            serde_json::json!({}),
        );
        assert_eq!(tool_error_code(&err), Some("CONTACT_REQUIRED"));
        assert!(mcp_error_is_client_refusal(&err));

        let db_err = tool_util::legacy_tool_error(
            "DATABASE_ERROR",
            "db exploded",
            false,
            serde_json::json!({}),
        );
        assert_eq!(tool_error_code(&db_err), Some("DATABASE_ERROR"));
        assert!(!mcp_error_is_client_refusal(&db_err));

        // Errors without a legacy payload have no extractable code and are
        // never classified as client refusals.
        let bare =
            fastmcp::prelude::McpError::new(fastmcp::McpErrorCode::InternalError, "internal panic");
        assert_eq!(tool_error_code(&bare), None);
        assert!(!mcp_error_is_client_refusal(&bare));
    }

    // -- cluster constants test --

    #[test]
    fn cluster_constants_are_distinct() {
        let all = [
            clusters::INFRASTRUCTURE,
            clusters::IDENTITY,
            clusters::MESSAGING,
            clusters::CONTACT,
            clusters::FILE_RESERVATIONS,
            clusters::SEARCH,
            clusters::WORKFLOW_MACROS,
            clusters::PRODUCT_BUS,
            clusters::BUILD_SLOTS,
        ];
        let unique: std::collections::HashSet<&str> = all.iter().copied().collect();
        assert_eq!(all.len(), unique.len(), "all cluster names must be unique");
    }
}
