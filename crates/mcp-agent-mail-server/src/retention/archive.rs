//! Background worker for retention/quota reporting and message retention.
//!
//! Mirrors legacy Python `_worker_retention_quota` in `http.py`:
//! - Walk `storage_root` to compute per-project statistics
//! - Report old messages, inbox counts, attachment sizes
//! - Emit quota warnings when limits exceeded
//! - Best-effort: suppress all errors, never crash server
//!
//! GH#273 adds a real (non-report-only) message retention phase: when
//! `MESSAGES_RETENTION_DAYS` > 0, each cycle hard-deletes settled messages
//! (read by every recipient, acknowledged by every recipient where the
//! message requires it) older than the horizon from the live SQLite tables in
//! bounded batches after verifying their complete committed archive — the
//! per-project git archive retains the durable history,
//! following the `prune_released_file_reservations` precedent (GH#154). When
//! the knob is off, the phase stays report-only and logs what WOULD be pruned
//! at the `retention_max_age_days` horizon.
//!
//! br-8j6cb adds non-destructive message archive healing on this same worker.
//! File-backed mailboxes enable it by default; set
//! `AM_MESSAGE_ARCHIVE_RECONCILE_ENABLED=false` to disable it. Bounded recent
//! catch-up and rotating history passes run once per minute in steady state.
//! Successful, uncontended catch-up batches run in finite bursts. All repair
//! lanes share a cooperative 250 ms quantum; actual active wall time, including
//! slow batches and observers, earns four times as much rest for a 20% worker
//! duty target. This is not a hard I/O deadline or a limit on other threads.
//! Each batch retains its original limits and checkpoint. Reporting/pruning
//! retain their configured cadence.
//! Each repair lane keeps its own deadline: a retry or backlog in one lane
//! must not turn healthy peer lanes into once-per-second database scans.
//! Repair never sends
//! another message or changes read/ack state. Its per-pass result is not a
//! whole-mailbox or attachment-durability certificate.
//!
//! Agent lifecycle profiles have a separate default-on pass. Set
//! `AM_AGENT_ARCHIVE_RECONCILE_ENABLED=false` to pause it while leaving message
//! durability repair enabled. Disabling message repair does not disable agents.
//!
//! Terminal reservation releases also converge without another client read.
//! Set `AM_RESERVATION_ARCHIVE_RECONCILE_ENABLED=false` to disable this separate
//! default-on pass. It preserves foreign-generation and conflicting artifacts.
//! Unexpired leases are checked every minute. A finished whole-history round
//! rests twelve times its own duration (at most six hours) before the next.
//! Runnable scans request a short follow-up; cooling retry debt uses its
//! earliest deadline, bounded by the normal discovery interval. Repeated
//! no-progress contention backs off. Round-robin lane admission prevents a
//! slow lane from monopolizing every turn without bypassing per-ID cooldowns
//! or publication locks.
//!
//! Committed receipt and contact changes have an independent durable outbox.
//! Its default-on lane finishes publication after crashes or archive failures,
//! including when no later client request arrives. Set
//! `AM_RECOVERY_STATE_RECONCILE_ENABLED=false` to pause this lane. Each pass
//! publishes at most 32 records per batch within the same shared work quantum.
//!
//! The worker runs on a dedicated OS thread with `std::thread::sleep` between
//! iterations, matching the pattern in `cleanup.rs` and `ack_ttl.rs`.
//! Unwinding runs restart on that same owned thread after bounded backoff.
//! Pools and recovery cursors are recreated; only the original process-start
//! anchor and reporting/pruning cadence survive the failed run.

#![forbid(unsafe_code)]

mod agent_catch_up;
mod catch_up;
mod reservation_catch_up;
mod schedule;
mod state_catch_up;
mod supervisor;

use asupersync::Cx;
use fastmcp_core::block_on;
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::{
    DbPool, DbPoolConfig, create_pool, now_micros, queries::count_prunable_messages,
};
use mcp_agent_mail_storage::recovery::agent_reconcile::{self, AgentReconcileCursor};
use mcp_agent_mail_storage::recovery::message_reconcile::database::{
    self as message_archive_reconcile, ArchivePruneCursor, ArchivePruneReport, ReconcileCursor,
};
use mcp_agent_mail_storage::recovery::reservation_reconcile::{self, ReservationReconcileCursor};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const ARTIFACT_REPORT_SCHEMA_VERSION: u32 = 1;
const LARGE_ARTIFACT_ROOT_WARN_BYTES: u64 = 512 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

/// Global shutdown flag for the retention worker.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Worker handle for join-on-shutdown.
static WORKER: std::sync::LazyLock<Mutex<Option<std::thread::JoinHandle<()>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

/// Wall-clock µs after which this process may have accepted writes
/// (br-kp1in.14): messages created earlier cannot be in its write-behind queue.
static SETTLED_BEFORE_US: std::sync::OnceLock<i64> = std::sync::OnceLock::new();

/// Record, once per process, that startup recovery has finished and the server
/// is about to accept writes. Call on every serving path before serving; the
/// first worker start is the fallback anchor.
pub fn anchor_settled_writes() {
    let _ = SETTLED_BEFORE_US.get_or_init(mcp_agent_mail_db::now_micros);
}

fn maintenance_worker_enabled(config: &Config) -> bool {
    config.retention_report_enabled
        || config.quota_enabled
        || config.messages_retention_days > 0
        || message_archive_reconcile::enabled(config)
        || agent_reconcile::enabled(config)
        || reservation_reconcile::enabled(config)
        || state_catch_up::enabled(config)
}

fn maintenance_poll_interval(report_interval: Duration, repair_enabled: bool) -> Duration {
    if repair_enabled {
        report_interval.min(Duration::from_secs(60))
    } else {
        report_interval
    }
}

fn report_is_due(elapsed: Option<Duration>, interval: Duration) -> bool {
    elapsed.is_none_or(|elapsed| elapsed >= interval)
}

/// Minimum pause for runnable repair or scan work. The worker's aggregate
/// elapsed-time rest can increase it; cooling debt has a separate deadline.
const REPAIR_CATCH_UP_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Base delay for runnable scan work. The typed scheduler handles cooled retry
/// debt, contention and source/resource pauses separately. Reporting/pruning
/// keep their own `report_is_due` schedule, and aggregate duty pacing applies
/// after every worker turn.
fn next_poll_interval(poll_interval: Duration, repair_backlog: bool) -> Duration {
    if repair_backlog {
        REPAIR_CATCH_UP_POLL_INTERVAL.min(poll_interval)
    } else {
        poll_interval
    }
}

/// Start the retention/quota/message-reconciliation worker when needed.
///
/// Must be called at most once. Subsequent calls are no-ops.
pub fn start(config: &Config) {
    if !maintenance_worker_enabled(config) {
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
        // Anchored before this process serves any write and kept for its life
        // (a restarted worker does not restart the write-behind queue): older
        // rows cannot be in flight here, so crash-lost mail is repairable on
        // the first pass.
        let settled_before_us = *SETTLED_BEFORE_US.get_or_init(mcp_agent_mail_db::now_micros);
        SHUTDOWN.store(false, Ordering::Release);
        match std::thread::Builder::new()
            .name("retention-quota".into())
            .stack_size(mcp_agent_mail_core::worker_stack_size())
            .spawn(move || {
                supervisor::run(
                    &SHUTDOWN,
                    |last_report| retention_loop(&config, settled_before_us, last_report),
                    sleep_with_shutdown,
                    |restart| {
                        warn!(target: "maintenance", event = "archive_maintenance_restarted",
                            panicked = restart.panicked, retry_in_secs = restart.delay.as_secs(),
                            "archive maintenance exited unexpectedly; restarting from authoritative storage");
                    },
                );
            }) {
            Ok(handle) => {
                *worker = Some(handle);
            }
            Err(err) => {
                drop(worker);
                warn!(
                    error = %err,
                    "failed to spawn retention/quota worker; continuing without retention background scans"
                );
                return;
            }
        }
    }
    drop(worker);
}

/// Signal the worker without waiting for its current operation to complete.
pub fn request_shutdown() {
    let _worker = WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    SHUTDOWN.store(true, Ordering::Release);
}

/// Stop and join the worker before closing the mailbox.
pub fn shutdown() {
    let mut worker = WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    SHUTDOWN.store(true, Ordering::Release);
    if let Some(handle) = worker.take() {
        let _ = handle.join();
    }
}

/// Whether retention needs a DB pool: either real message pruning (GH#273)
/// or the report-only would-prune counter. Archive repair is independent.
const fn message_retention_needs_db(config: &Config) -> bool {
    config.messages_retention_days > 0
        || (config.retention_report_enabled && config.retention_max_age_days > 0)
}

fn retention_pool_config(config: &Config) -> DbPoolConfig {
    let mut pool_config = DbPoolConfig::from_env();
    pool_config.database_url.clone_from(&config.database_url);
    // Never rediscover an ambient archive root after the server has resolved
    // its mailbox. Reconciliation verifies this exact source/root binding.
    pool_config.storage_root = Some(config.storage_root.clone());
    pool_config.min_connections = 1;
    pool_config.max_connections = 1;
    pool_config.warmup_connections = 0;
    // Startup already ran readiness_check with migrations before workers.
    pool_config.run_migrations = false;
    pool_config
}

/// Pool construction can create SQLite sidecars before a repair lane reaches
/// its own disk-pressure check. Refuse that first write boundary as well.
/// `None` is a resource pause, not a failed source or an empty successful scan.
/// Existing pools remain owned by the worker; each repair lane still checks
/// pressure immediately before its checkpointed batch.
fn create_retention_pool_if_admitted(
    config: &Config,
    pressure: u64,
) -> Option<mcp_agent_mail_db::DbResult<DbPool>> {
    if pressure >= mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64() {
        return None;
    }
    Some(create_pool(&retention_pool_config(config)))
}

fn retention_loop(config: &Config, settled_before_us: i64, last_report: &mut Option<Instant>) {
    let interval = Duration::from_secs(config.retention_report_interval_seconds.max(60));
    let message_repair_enabled = message_archive_reconcile::enabled(config);
    let agent_repair_enabled = agent_reconcile::enabled(config);
    let reservation_repair_enabled = reservation_reconcile::enabled(config);
    let state_repair_enabled = state_catch_up::enabled(config);
    let repair_enabled = message_repair_enabled
        || agent_repair_enabled
        || reservation_repair_enabled
        || state_repair_enabled;
    let poll_interval = maintenance_poll_interval(interval, repair_enabled);
    let mut repair_schedule = schedule::RepairSchedule::new(
        poll_interval,
        [
            message_repair_enabled,
            agent_repair_enabled,
            reservation_repair_enabled,
            state_repair_enabled,
        ],
    );
    let startup_delay = poll_interval.min(Duration::from_secs(10));
    let needs_db = message_retention_needs_db(config) || repair_enabled;
    let mut pool: Option<DbPool> = None;
    let mut cursor = ReconcileCursor::settled_before(settled_before_us);
    let mut agent_cursor = AgentReconcileCursor::default();
    let mut reservation_cursor = ReservationReconcileCursor::default();
    let mut state_cursor = state_catch_up::Cursor::default();
    let mut reservation_last_repair_us: Option<i64> = None;
    let mut reservation_progress_warned = false;
    let mut prune_cursor = ArchivePruneCursor::default();

    info!(
        interval_secs = interval.as_secs(),
        poll_interval_secs = poll_interval.as_secs(),
        message_archive_reconcile_enabled = message_repair_enabled,
        agent_archive_reconcile_enabled = agent_repair_enabled,
        reservation_release_reconcile_enabled = reservation_repair_enabled,
        recovery_state_reconcile_enabled = state_repair_enabled,
        retention_enabled = config.retention_report_enabled,
        quota_enabled = config.quota_enabled,
        messages_retention_days = config.messages_retention_days,
        storage_root = %config.storage_root.display(),
        "retention/quota report worker started"
    );

    if startup_delay > Duration::ZERO {
        info!(
            startup_delay_secs = startup_delay.as_secs(),
            "retention/quota worker startup delay engaged"
        );
        if sleep_with_shutdown(startup_delay) {
            return;
        }
    }

    loop {
        if SHUTDOWN.load(Ordering::Acquire) {
            info!("retention/quota report worker shutting down");
            return;
        }
        let turn = schedule::MaintenanceTurn::new(Instant::now());

        // Retry admission on a later tick instead of permanently disabling
        // healing after a transient startup failure or a retired pool.
        // Resource pressure is checked before opening the source, not only
        // inside a repair batch after SQLite has already created sidecars.
        if needs_db
            && pool.is_none()
            && let Some(result) = create_retention_pool_if_admitted(
                config,
                mcp_agent_mail_core::global_metrics()
                    .system
                    .disk_pressure_level
                    .load(),
            )
        {
            match result {
                Ok(created) => pool = Some(created),
                Err(error) => {
                    warn!(
                        error = %error,
                        "maintenance DB pool unavailable; retrying on the next scheduled cycle"
                    );
                }
            }
        }

        // A busy lane wakes this thread, not every other lane. Check its
        // deadline before borrowing the pool, creating a Cx or reading SQL.
        // Missing pools and errors get the normal retry delay, without a
        // fabricated successful storage report or a discarded repair cursor.
        // All repair lanes spend one shared quantum. Rotate the starting lane
        // after actual admission so a slow message/Git operation cannot starve
        // profiles, releases or receipts. Skipped deadlines consume no source I/O.
        for lane in repair_schedule.lane_order() {
            if SHUTDOWN.load(Ordering::Acquire) || turn.exhausted(Instant::now()) {
                break;
            }
            match lane {
                schedule::Lane::Messages => {
                    if let Some(Err(error)) = repair_schedule.run_in_turn_if_due(
                        &turn,
                        schedule::Lane::Messages,
                        Instant::now,
                        || {
                            if SHUTDOWN.load(Ordering::Acquire) {
                                return None;
                            }
                            let live_pool = pool.as_ref()?;
                            let cx = worker_cx();
                            Some(catch_up::run(
                                &cx,
                                live_pool,
                                config,
                                &mut cursor,
                                &SHUTDOWN,
                                &turn,
                                |report| {
                                    if report.scanned > 0 || report.interrupted {
                                        info!(
                                            target: "maintenance",
                                            event = "message_archive_reconcile",
                                            scanned = report.scanned,
                                            unchanged = report.unchanged,
                                            repaired = report.repaired,
                                            files_created = report.files_created,
                                            deferred = report.deferred,
                                            deferred_transient = report.deferred_transient,
                                            deferred_conflict = report.deferred_conflict,
                                            retry_len = report.retry_len,
                                            payload_bytes = report.payload_bytes,
                                            interrupted = report.interrupted,
                                            budget_exhausted = report.budget_exhausted,
                                            "bounded message archive reconciliation pass completed"
                                        );
                                    }
                                },
                            ))
                        },
                    ) {
                        warn!(
                            target: "maintenance",
                            event = "message_archive_reconcile_source_unavailable",
                            error = %error,
                            "message archive reconciliation refused; preserving source and retrying next cycle"
                        );
                        // A verified recovery may have replaced the live generation.
                        // Reacquire through ordinary pool admission on the next tick.
                        pool = None;
                    }
                }

                schedule::Lane::Agents => {
                    if let Some(Err(error)) = repair_schedule.run_in_turn_if_due(
                        &turn,
                        schedule::Lane::Agents,
                        Instant::now,
                        || {
                            if SHUTDOWN.load(Ordering::Acquire) {
                                return None;
                            }
                            let live_pool = pool.as_ref()?;
                            let cx = worker_cx();
                            Some(agent_catch_up::run(
                                &cx,
                                live_pool,
                                config,
                                &mut agent_cursor,
                                &SHUTDOWN,
                                &turn,
                                |report| {
                                    if report.scanned > 0 || report.interrupted {
                                        info!(
                                            target: "maintenance",
                                            event = "agent_archive_reconcile",
                                            scanned = report.scanned,
                                            unchanged = report.unchanged,
                                            repaired = report.repaired,
                                            deferred = report.deferred,
                                            suppressed_conflicts = report.suppressed_conflicts,
                                            conflict_len = report.conflict_len,
                                            conflict_evicted = report.conflict_evicted,
                                            interrupted = report.interrupted,
                                            budget_exhausted = report.budget_exhausted,
                                            "bounded agent profile reconciliation pass completed"
                                        );
                                    }
                                },
                            ))
                        },
                    ) {
                        warn!(
                            target: "maintenance",
                            event = "agent_archive_reconcile_source_unavailable",
                            error = %error,
                            "agent profile reconciliation refused; retrying next cycle"
                        );
                        pool = None;
                    }
                }

                schedule::Lane::Reservations => {
                    if let Some(Err(error)) = repair_schedule.run_in_turn_if_due(
            &turn,
            schedule::Lane::Reservations,
            Instant::now,
            || {
                if SHUTDOWN.load(Ordering::Acquire) {
                    return None;
                }
                let live_pool = pool.as_ref()?;
                let cx = worker_cx();
                Some(reservation_catch_up::run(
                    &cx,
                    live_pool,
                    config,
                    &mut reservation_cursor,
                    &SHUTDOWN,
                    &turn,
                    |report| {
                        if report.scanned > 0 || report.interrupted || report.retry_len > 0 {
                            info!(target: "maintenance", event = "reservation_release_archive_reconcile",
                                scanned = report.scanned, unchanged = report.unchanged,
                                attempted = report.attempted, repaired = report.repaired, deferred = report.deferred,
                                deferred_transient = report.deferred_transient, retry_len = report.retry_len,
                                publication_fence_busy = report.publication_fence_busy,
                                interrupted = report.interrupted, budget_exhausted = report.budget_exhausted,
                                "bounded terminal reservation release reconciliation pass completed");
                        }
                        // `am doctor health` reads this to tell drift that is
                        // converging from a reconciler that stopped repairing it.
                        if !report.interrupted {
                            let pass_us = now_micros();
                            if report.repaired > 0 {
                                reservation_last_repair_us = Some(pass_us);
                            }
                            let progress = reservation_reconcile::ReservationReconcileProgress {
                                pid: std::process::id(),
                                pass_us,
                                last_repair_us: reservation_last_repair_us,
                            };
                            match reservation_reconcile::record_progress(
                                &config.storage_root,
                                &progress,
                            ) {
                                Ok(()) => reservation_progress_warned = false,
                                Err(error) if !reservation_progress_warned => {
                                    reservation_progress_warned = true;
                                    warn!(target: "maintenance", event = "reservation_reconcile_progress_unrecorded",
                                        error = %error, "could not record reservation reconciliation progress for doctor health");
                                }
                                Err(_) => {}
                            }
                        }
                    },
                ))
            },
        ) {
            warn!(target: "maintenance", event = "reservation_release_reconcile_source_unavailable",
                error = %error, "reservation release reconciliation refused; retrying next cycle");
            pool = None;
        }
                }

                schedule::Lane::RecoveryState => {
                    if let Some(Err(error)) = repair_schedule.run_in_turn_if_due(
                        &turn,
                        schedule::Lane::RecoveryState,
                        Instant::now,
                        || {
                            if SHUTDOWN.load(Ordering::Acquire) {
                                return None;
                            }
                            let live_pool = pool.as_ref()?;
                            let cx = worker_cx();
                            Some(state_catch_up::run(
                                &cx,
                                live_pool,
                                config,
                                &mut state_cursor,
                                &SHUTDOWN,
                                &turn,
                            ))
                        },
                    ) {
                        warn!(target: "maintenance", event = "recovery_state_source_unavailable",
                            error = %error, "receipt and contact recovery deferred; retrying next cycle");
                        pool = None;
                    }
                }
            }
        }

        if SHUTDOWN.load(Ordering::Acquire) {
            return;
        }

        // Archive catch-up does not turn a long-interval filesystem inventory
        // or destructive retention sweep into a once-per-minute operation.
        if report_is_due(last_report.as_ref().map(Instant::elapsed), interval) {
            // The clock belongs to the supervisor, not this run. Record the
            // sweep's completion on both normal exit and unwind; restarting
            // archive repair must not accelerate opted-in destructive retention.
            let _report_attempt = supervisor::ReportAttempt::begin(last_report);
            if config.retention_report_enabled || config.quota_enabled {
                match run_retention_cycle(config) {
                    Ok(report) => {
                        info!(
                            target: "maintenance",
                            event = "retention_quota_report",
                            projects_scanned = report.projects_scanned,
                            total_attachment_bytes = report.total_attachment_bytes,
                            total_inbox_count = report.total_inbox_count,
                            warnings = report.warnings,
                            "retention/quota report completed"
                        );
                    }
                    Err(e) => {
                        warn!(error = %e, "retention/quota report cycle failed");
                    }
                }
            }

            // GH#273: keep the explicitly opted-in retention behavior separate
            // from the non-destructive, per-message archive repair result.
            if let Some(pool) = pool.as_ref() {
                run_message_retention_phase(config, pool, &mut prune_cursor);
            }
        }

        // Charge pool admission, every repair lane, observers and reporting to
        // the same measured turn. A non-preemptible operation that overruns the
        // quantum receives proportionally longer rest, not another immediate
        // round. The existing interruptible sleep keeps shutdown responsive.
        let completed = Instant::now();
        let delay = repair_schedule
            .next_delay(completed)
            .max(turn.rest(completed));
        tracing::debug!(target: "maintenance", event = "archive_maintenance_turn",
            active_ms = turn.elapsed(completed).as_millis(),
            rest_ms = delay.as_millis(),
            "archive maintenance turn completed with aggregate duty pacing");
        if sleep_with_shutdown(delay) {
            return;
        }
    }
}

/// Run the per-cycle message retention phase against the live DB (GH#273).
///
/// - `messages_retention_days > 0`: hard-delete settled messages older than
///   the horizon after complete archive verification, inspecting at most 32
///   candidates per sweep, one source-rechecked deletion per transaction.
/// - knob off, `retention_report_enabled` with `retention_max_age_days > 0`:
///   report-only — count age/receipt-eligible messages at the report horizon.
///   Archive verification is still required before any deletion.
///
/// Errors are logged and swallowed (legacy worker contract: never crash).
fn run_message_retention_phase(config: &Config, pool: &DbPool, cursor: &mut ArchivePruneCursor) {
    if config.messages_retention_days > 0 {
        match message_retention_prune(config, pool, cursor) {
            Ok(report) => {
                if report.scanned > 0 || report.pruned.more || report.interrupted {
                    info!(
                        target: "maintenance",
                        event = "messages_retention_prune",
                        deleted_messages = report.pruned.deleted_messages,
                        deleted_recipients = report.pruned.deleted_recipients,
                        more = report.pruned.more,
                        scanned = report.scanned,
                        archive_deferred = report.deferred,
                        archive_bytes = report.archive_bytes,
                        interrupted = report.interrupted,
                        budget_exhausted = report.budget_exhausted,
                        retention_days = config.messages_retention_days,
                        "pruned archive-verified settled messages; incomplete archive evidence remains in SQLite"
                    );
                }
            }
            Err(e) => {
                warn!(error = %e, "message retention prune failed; will retry next cycle");
            }
        }
    } else if config.retention_report_enabled && config.retention_max_age_days > 0 {
        match message_retention_would_prune(config, pool) {
            Ok(would_prune) => {
                if would_prune > 0 {
                    info!(
                        target: "maintenance",
                        event = "messages_retention_report",
                        would_prune,
                        report_horizon_days = config.retention_max_age_days,
                        "settled messages meet the report age/receipt criteria; \
                         complete archive verification is required before pruning; \
                         set MESSAGES_RETENTION_DAYS > 0 to enable verified pruning"
                    );
                }
            }
            Err(e) => {
                warn!(error = %e, "message retention would-prune report failed");
            }
        }
    }
}

/// Convert a day-count horizon to an absolute `older_than` microsecond cutoff.
fn horizon_older_than_us(days: u64) -> i64 {
    let retention_us = i64::try_from(days)
        .unwrap_or(i64::MAX)
        .saturating_mul(86_400)
        .saturating_mul(1_000_000);
    now_micros().saturating_sub(retention_us)
}

/// Borrow the runtime-installed ambient Cx (see `cleanup.rs` for rationale:
/// this worker thread has no parent Cx; `block_on` installs one with an
/// INFINITE budget, which is correct for a never-cancelled worker).
fn worker_cx() -> Cx {
    block_on(async {
        Cx::current().expect("Runtime::block_on installs an ambient Cx for the polled future")
    })
}

/// Verify durable archive copies before pruning each age-eligible message.
fn message_retention_prune(
    config: &Config,
    pool: &DbPool,
    cursor: &mut ArchivePruneCursor,
) -> Result<ArchivePruneReport, String> {
    let cx = worker_cx();
    let older_than_us = horizon_older_than_us(config.messages_retention_days);
    message_archive_reconcile::prune_archived_message_batch(
        &cx,
        pool,
        config,
        older_than_us,
        cursor,
        &SHUTDOWN,
    )
}

/// Count age/receipt eligibility at the report horizon without archive reads.
/// This report-only count does not establish that deletion can proceed.
fn message_retention_would_prune(config: &Config, pool: &DbPool) -> Result<u64, String> {
    let cx = worker_cx();
    let older_than_us = horizon_older_than_us(config.retention_max_age_days);
    match block_on(async { count_prunable_messages(&cx, pool, older_than_us).await }) {
        asupersync::Outcome::Ok(count) => Ok(count),
        other => Err(format!("count_prunable_messages failed: {other:?}")),
    }
}

fn sleep_with_shutdown(duration: std::time::Duration) -> bool {
    sleep_interruptibly(
        duration,
        || SHUTDOWN.load(Ordering::Acquire),
        std::thread::sleep,
    )
}

fn sleep_interruptibly(
    duration: Duration,
    mut stopped: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
) -> bool {
    let mut remaining = duration;
    while !remaining.is_zero() {
        if stopped() {
            return true;
        }
        let chunk = remaining.min(Duration::from_secs(1));
        sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
    false
}

fn path_existing_prefix_has_symlink(path: &Path) -> bool {
    let mut current = if path.is_absolute() {
        std::path::PathBuf::new()
    } else {
        match std::env::current_dir() {
            Ok(dir) => dir,
            Err(_) => return true,
        }
    };

    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            std::path::Component::RootDir => {
                current.push(Path::new(std::path::MAIN_SEPARATOR_STR));
            }
            std::path::Component::CurDir => continue,
            std::path::Component::ParentDir => current.push(".."),
            std::path::Component::Normal(part) => current.push(part),
        }

        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return true,
        }
    }

    false
}

fn is_real_directory(path: &Path) -> bool {
    !path_existing_prefix_has_symlink(path)
        && std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

/// Summary of a retention/quota report cycle.
struct RetentionReport {
    projects_scanned: usize,
    total_attachment_bytes: u64,
    total_inbox_count: u64,
    warnings: usize,
}

/// Read-only artifact retention inventory for operator-facing doctor output.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactRetentionReport {
    pub schema_version: u32,
    pub generated_at: String,
    pub repo_root: String,
    pub storage_root: String,
    pub totals: ArtifactRetentionTotals,
    pub disk: ArtifactDiskReport,
    pub roots: Vec<ArtifactRootReport>,
    pub largest_roots: Vec<ArtifactRootReport>,
    pub warnings: Vec<ArtifactRetentionWarning>,
    pub safe_remediation: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactRetentionTotals {
    pub roots_reported: usize,
    pub roots_existing: usize,
    pub total_bytes: u64,
    pub total_files: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactDiskReport {
    pub pressure: String,
    pub effective_free_bytes: Option<u64>,
    pub storage_probe_path: String,
    pub db_probe_path: Option<String>,
    pub warning_threshold_bytes: u64,
    pub critical_threshold_bytes: u64,
    pub fatal_threshold_bytes: u64,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactRootReport {
    pub name: String,
    pub path: String,
    pub retention_class: String,
    pub review_after_days: u64,
    pub delete_after_days: Option<u64>,
    pub bytes: u64,
    pub files: u64,
    pub exists: bool,
    pub scan_error: Option<String>,
    pub safe_remediation: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactRetentionWarning {
    pub severity: String,
    pub code: String,
    pub detail: String,
    pub largest_roots: Vec<ArtifactRootReport>,
    pub safe_remediation: String,
}

#[derive(Debug, Clone, Copy)]
struct DirectoryStats {
    bytes: u64,
    files: u64,
}

impl DirectoryStats {
    const fn empty() -> Self {
        Self { bytes: 0, files: 0 }
    }
}

/// Build a read-only artifact retention report for repository and mailbox roots.
#[must_use]
pub fn artifact_retention_report(
    config: &Config,
    repo_root: &Path,
    largest_limit: usize,
) -> ArtifactRetentionReport {
    let mut roots = Vec::new();
    push_repo_artifact_roots(&mut roots, repo_root);
    push_storage_artifact_roots(&mut roots, &config.storage_root);

    let totals = ArtifactRetentionTotals {
        roots_reported: roots.len(),
        roots_existing: roots.iter().filter(|root| root.exists).count(),
        total_bytes: roots
            .iter()
            .fold(0u64, |total, root| total.saturating_add(root.bytes)),
        total_files: roots
            .iter()
            .fold(0u64, |total, root| total.saturating_add(root.files)),
    };

    let mut largest_roots: Vec<ArtifactRootReport> = roots
        .iter()
        .filter(|root| root.exists && root.bytes > 0)
        .cloned()
        .collect();
    largest_roots.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.name.cmp(&right.name))
    });
    largest_roots.truncate(largest_limit.max(1));

    let disk_sample = mcp_agent_mail_core::disk::sample_disk(config);
    let disk = ArtifactDiskReport {
        pressure: disk_sample.pressure.label().to_string(),
        effective_free_bytes: disk_sample.effective_free_bytes,
        storage_probe_path: disk_sample.storage_probe_path.display().to_string(),
        db_probe_path: disk_sample
            .db_probe_path
            .map(|path| path.display().to_string()),
        warning_threshold_bytes: config.disk_space_warning_mb.saturating_mul(MIB),
        critical_threshold_bytes: config.disk_space_critical_mb.saturating_mul(MIB),
        fatal_threshold_bytes: config.disk_space_fatal_mb.saturating_mul(MIB),
        errors: disk_sample.errors,
    };

    let warnings = artifact_retention_warnings(&totals, &disk, &largest_roots);

    ArtifactRetentionReport {
        schema_version: ARTIFACT_REPORT_SCHEMA_VERSION,
        generated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        repo_root: repo_root.display().to_string(),
        storage_root: config.storage_root.display().to_string(),
        totals,
        disk,
        roots,
        largest_roots,
        warnings,
        safe_remediation: vec![
            "No automatic deletion is performed by am doctor artifacts.".to_string(),
            "Archive a root before cleanup, for example: tar -C <parent> -czf /tmp/<root>.tgz <root>".to_string(),
            "After review, manually move stale evidence into a quarantine directory instead of deleting it.".to_string(),
        ],
    }
}

fn push_repo_artifact_roots(roots: &mut Vec<ArtifactRootReport>, repo_root: &Path) {
    push_artifact_root(
        roots,
        "tests_artifacts",
        repo_root.join("tests").join("artifacts"),
        "test_evidence",
        14,
        None,
        "Compress or move reviewed test evidence only after failure triage is complete.",
    );
    push_artifact_root(
        roots,
        "cli_test_artifacts",
        repo_root
            .join("crates")
            .join("mcp-agent-mail-cli")
            .join("tests")
            .join("artifacts"),
        "test_evidence",
        14,
        None,
        "Keep recent CLI proof artifacts; compress stale runs after the owning test is stable.",
    );
    push_artifact_root(
        roots,
        "refactor_artifacts",
        repo_root.join("refactor").join("artifacts"),
        "refactor_evidence",
        30,
        None,
        "Summarize durable findings in docs before moving old refactor ledgers to quarantine.",
    );
    push_artifact_root(
        roots,
        "docs_perf",
        repo_root.join("docs").join("perf"),
        "published_perf_evidence",
        90,
        None,
        "Treat committed performance evidence as long-lived; compress superseded raw bundles only.",
    );
    push_artifact_root(
        roots,
        "server_forensics",
        repo_root
            .join("crates")
            .join("mcp-agent-mail-server")
            .join("doctor")
            .join("forensics"),
        "forensic_evidence",
        90,
        None,
        "Preserve forensic bundles until the incident and follow-up issue are closed.",
    );
}

fn push_storage_artifact_roots(roots: &mut Vec<ArtifactRootReport>, storage_root: &Path) {
    let doctor_root = storage_root.join("doctor");
    push_artifact_root(
        roots,
        "doctor_reports",
        doctor_root.join("reports"),
        "doctor_evidence",
        30,
        None,
        "Keep the latest reports and archive older runs after incident review.",
    );
    push_artifact_root(
        roots,
        "doctor_forensics",
        doctor_root.join("forensics"),
        "forensic_evidence",
        90,
        None,
        "Archive forensic bundles before manual quarantine; never discard active incident evidence.",
    );
    push_artifact_root(
        roots,
        "doctor_archive_quarantine",
        doctor_root.join("archive-quarantine"),
        "quarantine_evidence",
        90,
        None,
        "Inspect quarantine entries, then archive or move them only with operator approval.",
    );
    push_artifact_root(
        roots,
        "doctor_quarantine",
        doctor_root.join("quarantine"),
        "quarantine_evidence",
        90,
        None,
        "Inspect quarantine entries, then archive or move them only with operator approval.",
    );
    push_artifact_root(
        roots,
        "storage_backups",
        storage_root.join("backups"),
        "recovery_backup",
        90,
        None,
        "Retain backups through the recovery window; archive older verified-good backups manually.",
    );
    push_project_attachment_roots(roots, storage_root);
}

fn push_project_attachment_roots(roots: &mut Vec<ArtifactRootReport>, storage_root: &Path) {
    let projects_root = storage_root.join("projects");
    if !is_real_directory(&projects_root) {
        return;
    }

    let Ok(entries) = std::fs::read_dir(projects_root) else {
        return;
    };
    let mut project_dirs: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() && !file_type.is_symlink() {
                Some(entry.path())
            } else {
                None
            }
        })
        .collect();
    project_dirs.sort();

    for project_dir in project_dirs {
        let Some(slug) = project_dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let attachments_dir = project_dir.join("attachments");
        if attachments_dir.exists() {
            push_artifact_root(
                roots,
                &format!("project_attachments:{slug}"),
                attachments_dir,
                "mail_attachment_evidence",
                90,
                None,
                "Attachments are message evidence; archive externally before any manual pruning.",
            );
        }
    }
}

fn push_artifact_root(
    roots: &mut Vec<ArtifactRootReport>,
    name: &str,
    path: PathBuf,
    retention_class: &str,
    review_after_days: u64,
    delete_after_days: Option<u64>,
    safe_remediation: &str,
) {
    roots.push(scan_artifact_root(
        name,
        path,
        retention_class,
        review_after_days,
        delete_after_days,
        safe_remediation,
    ));
}

fn scan_artifact_root(
    name: &str,
    path: PathBuf,
    retention_class: &str,
    review_after_days: u64,
    delete_after_days: Option<u64>,
    safe_remediation: &str,
) -> ArtifactRootReport {
    let metadata = std::fs::symlink_metadata(&path);
    let exists = metadata.is_ok();
    let scan_error = match metadata {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Some("root is a symlink; skipped for safety".to_string())
        }
        Ok(metadata) if !metadata.file_type().is_dir() => {
            Some("root exists but is not a directory; skipped".to_string())
        }
        Ok(_) => None,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => Some(format!("metadata error: {err}")),
    };
    let stats = if scan_error.is_none() {
        dir_stats(&path)
    } else {
        DirectoryStats::empty()
    };

    ArtifactRootReport {
        name: name.to_string(),
        path: path.display().to_string(),
        retention_class: retention_class.to_string(),
        review_after_days,
        delete_after_days,
        bytes: stats.bytes,
        files: stats.files,
        exists,
        scan_error,
        safe_remediation: safe_remediation.to_string(),
    }
}

fn artifact_retention_warnings(
    totals: &ArtifactRetentionTotals,
    disk: &ArtifactDiskReport,
    largest_roots: &[ArtifactRootReport],
) -> Vec<ArtifactRetentionWarning> {
    let mut warnings = Vec::new();
    let top_roots: Vec<ArtifactRootReport> = largest_roots.iter().take(3).cloned().collect();

    if disk.pressure != "ok" {
        warnings.push(ArtifactRetentionWarning {
            severity: disk.pressure.clone(),
            code: "disk_pressure".to_string(),
            detail: format!(
                "disk pressure is {}; artifact roots total {} bytes across {} files",
                disk.pressure, totals.total_bytes, totals.total_files
            ),
            largest_roots: top_roots,
            safe_remediation: "Archive the listed largest roots, verify the archive, then manually move stale evidence to quarantine. am doctor artifacts does not delete.".to_string(),
        });
    } else if let Some(free_bytes) = disk.effective_free_bytes {
        let near_warning_threshold = disk.warning_threshold_bytes > 0
            && free_bytes < disk.warning_threshold_bytes.saturating_mul(2);
        if near_warning_threshold && totals.total_bytes > 0 {
            warnings.push(ArtifactRetentionWarning {
                severity: "warning".to_string(),
                code: "approaching_disk_warning_threshold".to_string(),
                detail: format!(
                    "{} bytes free is within 2x the warning threshold; artifact roots account for {} bytes",
                    free_bytes, totals.total_bytes
                ),
                largest_roots: top_roots,
                safe_remediation: "Compress or externalize the listed roots before running large swarm or e2e jobs.".to_string(),
            });
        }
    }

    if let Some(root) = largest_roots
        .iter()
        .find(|root| root.bytes >= LARGE_ARTIFACT_ROOT_WARN_BYTES)
    {
        warnings.push(ArtifactRetentionWarning {
            severity: "info".to_string(),
            code: "large_artifact_root".to_string(),
            detail: format!("{} is {} bytes at {}", root.name, root.bytes, root.path),
            largest_roots: vec![root.clone()],
            safe_remediation: root.safe_remediation.clone(),
        });
    }

    warnings
}

/// Run a single retention/quota report cycle.
fn run_retention_cycle(config: &Config) -> Result<RetentionReport, String> {
    // Mailbox archive layout is `{storage_root}/projects/{project_slug}/...`.
    // Retention/quota logic should operate on per-project directories under `projects/`.
    let projects_root = config.storage_root.join("projects");
    if !is_real_directory(&projects_root) {
        return Ok(RetentionReport {
            projects_scanned: 0,
            total_attachment_bytes: 0,
            total_inbox_count: 0,
            warnings: 0,
        });
    }

    let mut report = RetentionReport {
        projects_scanned: 0,
        total_attachment_bytes: 0,
        total_inbox_count: 0,
        warnings: 0,
    };

    // Walk project directories under `{storage_root}/projects`.
    let entries = std::fs::read_dir(&projects_root).map_err(|e| {
        format!(
            "failed to read projects dir: {} ({e})",
            projects_root.display()
        )
    })?;

    for entry in entries {
        let Ok(entry) = entry else { continue };

        let path = entry.path();
        // Skip anything that isn't a real directory (avoid following symlinks).
        if entry
            .file_type()
            .is_ok_and(|ft| !ft.is_dir() || ft.is_symlink())
        {
            continue;
        }

        let project_name = entry.file_name().to_string_lossy().to_string();

        // Check if project matches ignore patterns.
        if should_ignore(&project_name, &config.retention_ignore_project_patterns) {
            continue;
        }

        report.projects_scanned = report.projects_scanned.saturating_add(1);

        // Scan attachments.
        let attachments_dir = path.join("attachments");
        let attachment_bytes = dir_size(&attachments_dir);
        report.total_attachment_bytes = report
            .total_attachment_bytes
            .saturating_add(attachment_bytes);

        // Scan inbox (count .md files under agents/*/inbox/).
        let agents_dir = path.join("agents");
        let inbox_count = count_inbox_files(&agents_dir);
        report.total_inbox_count = report.total_inbox_count.saturating_add(inbox_count);

        // Quota checks.
        if config.quota_enabled {
            if config.quota_attachments_limit_bytes > 0
                && attachment_bytes > config.quota_attachments_limit_bytes
            {
                warn!(
                    target: "maintenance",
                    event = "quota_exceeded",
                    project = %project_name,
                    resource = "attachments",
                    current_bytes = attachment_bytes,
                    limit_bytes = config.quota_attachments_limit_bytes,
                    "attachment quota exceeded"
                );
                report.warnings = report.warnings.saturating_add(1);
            }

            if config.quota_inbox_limit_count > 0 && inbox_count > config.quota_inbox_limit_count {
                warn!(
                    target: "maintenance",
                    event = "quota_exceeded",
                    project = %project_name,
                    resource = "inbox",
                    current_count = inbox_count,
                    limit_count = config.quota_inbox_limit_count,
                    "inbox quota exceeded"
                );
                report.warnings = report.warnings.saturating_add(1);
            }
        }

        // Retention age check (report only, non-destructive).
        if config.retention_report_enabled && config.retention_max_age_days > 0 {
            let old_count = count_old_messages(&agents_dir, config.retention_max_age_days);
            if old_count > 0 {
                info!(
                    target: "maintenance",
                    event = "retention_age_report",
                    project = %project_name,
                    old_message_count = old_count,
                    max_age_days = config.retention_max_age_days,
                    "project has messages older than retention threshold"
                );
            }
        }
    }

    Ok(report)
}

/// Check if a project name matches any ignore pattern.
///
/// Supports simple glob: `*` matches any sequence of characters.
fn should_ignore(name: &str, patterns: &[String]) -> bool {
    for pattern in patterns {
        let pat = pattern.trim();
        if pat.is_empty() {
            continue;
        }

        if wildcard_match(pat, name) {
            return true;
        }
    }
    false
}

fn wildcard_match(pattern: &str, name: &str) -> bool {
    // Fast path: no wildcards
    if !pattern.contains('*') {
        return pattern == name;
    }

    // Split pattern by '*' and ensure all segments match in order
    let segments: Vec<&str> = pattern.split('*').collect();

    // If it's just "*"
    if segments.len() == 2 && segments[0].is_empty() && segments[1].is_empty() {
        return true;
    }

    let mut current_name = name;

    for (i, segment) in segments.iter().enumerate() {
        if i == 0 {
            // First segment must match prefix
            if !current_name.starts_with(segment) {
                return false;
            }
            current_name = &current_name[segment.len()..];
        } else if i == segments.len() - 1 {
            // Last segment must match suffix
            if !current_name.ends_with(segment) {
                return false;
            }
        } else {
            // Middle segments must be found in order
            if segment.is_empty() {
                continue;
            }
            if let Some(pos) = current_name.find(segment) {
                current_name = &current_name[pos + segment.len()..];
            } else {
                return false;
            }
        }
    }
    true
}

/// Recursively compute total size of a directory in bytes.
fn dir_size(path: &Path) -> u64 {
    dir_stats(path).bytes
}

fn dir_stats(path: &Path) -> DirectoryStats {
    if !is_real_directory(path) {
        return DirectoryStats::empty();
    }

    let mut stats = DirectoryStats::empty();
    let mut stack = vec![path.to_path_buf()];

    while let Some(current) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(current) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() {
                    continue;
                }

                let p = entry.path();
                if ft.is_file() {
                    stats.bytes = stats
                        .bytes
                        .saturating_add(entry.metadata().map_or(0, |m| m.len()));
                    stats.files = stats.files.saturating_add(1);
                } else if ft.is_dir() {
                    stack.push(p);
                }
            }
        }
    }
    stats
}

/// Count .md files recursively under agents/*/inbox/.
fn count_inbox_files(agents_dir: &Path) -> u64 {
    if !is_real_directory(agents_dir) {
        return 0;
    }

    let mut count = 0u64;
    if let Ok(agents) = std::fs::read_dir(agents_dir) {
        for agent in agents.flatten() {
            let Ok(agent_type) = agent.file_type() else {
                continue;
            };
            if !agent_type.is_dir() || agent_type.is_symlink() {
                continue;
            }
            let inbox = agent.path().join("inbox");
            if is_real_directory(&inbox) {
                count = count.saturating_add(count_md_files_recursive(&inbox));
            }
        }
    }
    count
}

/// Recursively count .md files in a directory.
fn count_md_files_recursive(dir: &Path) -> u64 {
    if !is_real_directory(dir) {
        return 0;
    }

    let mut count = 0u64;
    let mut stack = vec![dir.to_path_buf()];

    while let Some(current) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(current) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() {
                    continue;
                }

                let p = entry.path();
                if ft.is_file() {
                    if p.extension().is_some_and(|e| e == "md") {
                        count = count.saturating_add(1);
                    }
                } else if ft.is_dir() {
                    stack.push(p);
                }
            }
        }
    }
    count
}

/// Count messages older than `max_age_days` under agents/*/inbox/.
fn count_old_messages(agents_dir: &Path, max_age_days: u64) -> usize {
    if !is_real_directory(agents_dir) {
        return 0;
    }

    let Ok(max_age_days) = i64::try_from(max_age_days) else {
        return 0;
    };
    let Some(max_age) = chrono::TimeDelta::try_days(max_age_days) else {
        return 0;
    };

    let mut count = 0usize;
    let cutoff = chrono::Utc::now()
        .checked_sub_signed(max_age)
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC);

    if let Ok(agents) = std::fs::read_dir(agents_dir) {
        for agent in agents.flatten() {
            let Ok(agent_type) = agent.file_type() else {
                continue;
            };
            if !agent_type.is_dir() || agent_type.is_symlink() {
                continue;
            }
            let inbox = agent.path().join("inbox");
            if !is_real_directory(&inbox) {
                continue;
            }

            let mut stack = vec![inbox];

            while let Some(current) = stack.pop() {
                if let Ok(entries) = std::fs::read_dir(current) {
                    for entry in entries.flatten() {
                        let Ok(ft) = entry.file_type() else {
                            continue;
                        };
                        if ft.is_symlink() {
                            continue;
                        }

                        let p = entry.path();
                        if ft.is_file() {
                            if p.extension().is_some_and(|e| e == "md") {
                                if let Ok(meta) = entry.metadata() {
                                    if let Ok(modified) = meta.modified() {
                                        let dt: chrono::DateTime<chrono::Utc> = modified.into();
                                        if dt < cutoff {
                                            count = count.saturating_add(1);
                                        }
                                    }
                                }
                            }
                        } else if ft.is_dir() {
                            stack.push(p);
                        }
                    }
                }
            }
        }
    }
    count
}

/// Count files older than cutoff in a directory tree.
#[allow(dead_code)]
fn count_old_files_recursive(dir: &Path, cutoff: std::time::SystemTime) -> u64 {
    if !is_real_directory(dir) {
        return 0;
    }

    let mut count = 0u64;
    let mut stack = vec![dir.to_path_buf()];

    while let Some(current) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(current) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() {
                    continue;
                }

                let p = entry.path();
                if ft.is_file() && p.extension().is_some_and(|e| e == "md") {
                    if let Ok(metadata) = entry.metadata()
                        && let Ok(modified) = metadata.modified()
                        && modified < cutoff
                    {
                        count += 1;
                    }
                } else if ft.is_dir() {
                    stack.push(p);
                }
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_repair_starts_without_enabling_destructive_retention() {
        let config = Config::default();
        for mask in 0..16 {
            let messages = mask & 1 != 0;
            let agents = mask & 2 != 0;
            let reservations = mask & 4 != 0;
            let state = mask & 8 != 0;
            mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[
                    (
                        "AM_MESSAGE_ARCHIVE_RECONCILE_ENABLED",
                        if messages { "true" } else { "false" },
                    ),
                    (
                        "AM_AGENT_ARCHIVE_RECONCILE_ENABLED",
                        if agents { "true" } else { "false" },
                    ),
                    (
                        "AM_RESERVATION_ARCHIVE_RECONCILE_ENABLED",
                        if reservations { "true" } else { "false" },
                    ),
                    (
                        "AM_RECOVERY_STATE_RECONCILE_ENABLED",
                        if state { "true" } else { "false" },
                    ),
                ],
                || {
                    assert_eq!(message_archive_reconcile::enabled(&config), messages);
                    assert_eq!(agent_reconcile::enabled(&config), agents);
                    assert_eq!(reservation_reconcile::enabled(&config), reservations);
                    assert_eq!(state_catch_up::enabled(&config), state);
                    assert_eq!(
                        maintenance_worker_enabled(&config),
                        mask != 0,
                        "mask={mask}"
                    );
                },
            );
        }
        assert!(!message_retention_needs_db(&config));
        let selected = retention_pool_config(&config);
        assert_eq!(selected.database_url, config.database_url);
        assert_eq!(
            selected.storage_root.as_deref(),
            Some(config.storage_root.as_path())
        );
        assert_eq!(selected.max_connections, 1);
        assert!(!selected.run_migrations);
    }

    #[test]
    fn disabled_archive_repair_keeps_requested_retention_and_reporting() {
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("AM_MESSAGE_ARCHIVE_RECONCILE_ENABLED", "false"),
                ("AM_AGENT_ARCHIVE_RECONCILE_ENABLED", "false"),
                ("AM_RESERVATION_ARCHIVE_RECONCILE_ENABLED", "false"),
                ("AM_RECOVERY_STATE_RECONCILE_ENABLED", "false"),
            ],
            || {
                assert!(!maintenance_worker_enabled(&Config::default()));
                for config in [
                    Config {
                        retention_report_enabled: true,
                        ..Config::default()
                    },
                    Config {
                        quota_enabled: true,
                        ..Config::default()
                    },
                    Config {
                        messages_retention_days: 1,
                        ..Config::default()
                    },
                ] {
                    assert!(maintenance_worker_enabled(&config));
                }
            },
        );
    }

    #[test]
    fn repair_backlog_shortens_only_the_next_pass_pause() {
        let poll = maintenance_poll_interval(Duration::from_secs(3600), true);
        // Steady state keeps the once-per-minute cadence.
        assert_eq!(next_poll_interval(poll, false), Duration::from_secs(60));
        // A pass that exhausted its repair budget is followed within a second.
        assert_eq!(next_poll_interval(poll, true), Duration::from_secs(1));
        // Never longer than the configured poll.
        let fast_poll = Duration::from_millis(250);
        assert_eq!(next_poll_interval(fast_poll, true), fast_poll);
        // Reporting stays on its own interval regardless of catch-up passes.
        assert!(!report_is_due(
            Some(REPAIR_CATCH_UP_POLL_INTERVAL),
            Duration::from_secs(3600)
        ));
    }

    #[test]
    fn gh383_shutdown_interrupts_even_a_long_compensating_rest() {
        use std::cell::Cell;
        let slept = Cell::new(Duration::ZERO);
        assert!(sleep_interruptibly(
            Duration::from_secs(3_600),
            || slept.get() >= Duration::from_secs(2),
            |chunk| {
                assert!(chunk <= Duration::from_secs(1));
                slept.set(slept.get() + chunk);
            },
        ));
        assert_eq!(slept.get(), Duration::from_secs(2));
        assert!(sleep_interruptibly(
            Duration::from_secs(3_600),
            || true,
            |_| panic!("shutdown before rest must not sleep")
        ));
    }

    #[test]
    fn repair_polling_does_not_accelerate_reporting_or_pruning() {
        let interval = Duration::from_secs(3600);
        assert_eq!(
            maintenance_poll_interval(interval, true),
            Duration::from_secs(60)
        );
        assert_eq!(maintenance_poll_interval(interval, false), interval);
        assert!(report_is_due(None, interval));
        for seconds in [0, 60, 3599] {
            assert!(!report_is_due(Some(Duration::from_secs(seconds)), interval));
        }
        assert!(report_is_due(Some(interval), interval));
        assert!(report_is_due(
            Some(interval + Duration::from_secs(1)),
            interval
        ));
    }

    #[test]
    fn should_ignore_exact_match() {
        let patterns = vec!["demo".to_string(), "test*".to_string()];
        assert!(should_ignore("demo", &patterns));
        assert!(!should_ignore("production", &patterns));
    }

    #[test]
    fn should_ignore_glob_prefix() {
        let patterns = vec!["test*".to_string(), "testproj*".to_string()];
        assert!(should_ignore("testing", &patterns));
        assert!(should_ignore("testproject-1", &patterns));
        assert!(!should_ignore("mytest", &patterns));
    }

    #[test]
    fn should_ignore_glob_suffix() {
        let patterns = vec!["*-test".to_string()];
        assert!(should_ignore("my-test", &patterns));
        assert!(should_ignore("integration-test", &patterns));
        assert!(!should_ignore("test-my", &patterns));
    }

    #[test]
    fn should_ignore_glob_contains() {
        let patterns = vec!["*ignore*".to_string()];
        assert!(should_ignore("do-ignore-this", &patterns));
        assert!(should_ignore("ignore-this", &patterns));
        assert!(should_ignore("this-ignore", &patterns));
        assert!(!should_ignore("keep-this", &patterns));
    }

    #[test]
    fn should_ignore_empty_patterns() {
        let patterns: Vec<String> = vec![];
        assert!(!should_ignore("anything", &patterns));
    }

    #[test]
    fn dir_size_nonexistent_returns_zero() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing");
        assert!(!missing.exists());
        assert_eq!(dir_size(&missing), 0);
        assert!(
            !missing.exists(),
            "measuring a missing directory must not create it"
        );
    }

    #[test]
    fn dir_size_with_files() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "hello").unwrap();
        std::fs::write(tmp.path().join("b.txt"), "world!").unwrap();
        let size = dir_size(tmp.path());
        assert_eq!(size, 11); // "hello" (5) + "world!" (6)
    }

    #[test]
    fn count_inbox_files_structure() {
        let tmp = tempfile::tempdir().unwrap();
        let agent_dir = tmp
            .path()
            .join("GreenCastle")
            .join("inbox")
            .join("2026")
            .join("02");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("msg1.md"), "# Hello").unwrap();
        std::fs::write(agent_dir.join("msg2.md"), "# World").unwrap();
        std::fs::write(agent_dir.join("notes.txt"), "not counted").unwrap();

        let count = count_inbox_files(tmp.path());
        assert_eq!(count, 2);
    }

    #[test]
    fn retention_cycle_empty_storage() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::from_env();
        config.storage_root = tmp.path().to_path_buf();
        config.retention_report_enabled = true;
        config.quota_enabled = true;

        let report = run_retention_cycle(&config).unwrap();
        assert_eq!(report.projects_scanned, 0);
        assert_eq!(report.total_attachment_bytes, 0);
        assert_eq!(report.total_inbox_count, 0);
        assert_eq!(report.warnings, 0);
    }

    #[test]
    fn retention_cycle_with_project() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("projects").join("my-project");
        let attach = project.join("attachments");
        let agents = project
            .join("agents")
            .join("BlueBear")
            .join("inbox")
            .join("2026")
            .join("01");
        std::fs::create_dir_all(&attach).unwrap();
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(attach.join("file.bin"), vec![0u8; 100]).unwrap();
        std::fs::write(agents.join("msg.md"), "# Test").unwrap();

        let mut config = Config::from_env();
        config.storage_root = tmp.path().to_path_buf();
        config.retention_report_enabled = true;
        config.quota_enabled = true;
        config.quota_attachments_limit_bytes = 50; // Low limit to trigger warning.
        config.quota_inbox_limit_count = 0; // Disabled.
        config.retention_ignore_project_patterns = vec![];

        let report = run_retention_cycle(&config).unwrap();
        assert_eq!(report.projects_scanned, 1);
        assert_eq!(report.total_attachment_bytes, 100);
        assert_eq!(report.total_inbox_count, 1);
        assert_eq!(report.warnings, 1); // Attachment quota exceeded.
    }

    #[test]
    fn destructive_retention_disabled_by_default() {
        let config = Config::from_env();
        assert!(!config.retention_report_enabled);
        assert!(!config.quota_enabled);
        assert_eq!(
            config.messages_retention_days, 0,
            "message pruning must be opt-in (GH#273)"
        );
        assert!(!message_retention_needs_db(&config));
    }

    #[test]
    fn message_retention_needs_db_matrix() {
        let mut config = Config::default();
        assert!(!message_retention_needs_db(&config));

        config.messages_retention_days = 30;
        assert!(message_retention_needs_db(&config), "prune knob needs DB");

        config.messages_retention_days = 0;
        config.retention_report_enabled = true;
        config.retention_max_age_days = 180;
        assert!(
            message_retention_needs_db(&config),
            "report-only would-prune counter needs DB"
        );

        config.retention_max_age_days = 0;
        assert!(!message_retention_needs_db(&config));
    }

    /// GH#273: the worker phase prunes settled messages when the knob is on,
    /// never touches unread mail, and reports would-prune counts when off.
    #[test]
    fn message_retention_phase_prunes_settled_and_reports_when_off() {
        use asupersync::Outcome;
        use mcp_agent_mail_db::{DbPoolConfig, create_pool, now_micros, queries};

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("retention-messages.sqlite3");
        let storage_root = tmp.path().join("archive");
        std::fs::create_dir_all(&storage_root).unwrap();
        let pool_config = DbPoolConfig {
            database_url: format!(
                "sqlite:////{}",
                db_path.to_string_lossy().trim_start_matches('/')
            ),
            min_connections: 1,
            max_connections: 1,
            storage_root: Some(storage_root.clone()),
            ..Default::default()
        };
        let pool = create_pool(&pool_config).expect("create pool");
        let cx = asupersync::Cx::for_testing();

        let project_root = tmp.path().join("proj");
        std::fs::create_dir_all(&project_root).unwrap();
        let human_key = project_root.to_string_lossy().to_string();
        let project = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1")],
            || match fastmcp_core::block_on(async {
                queries::ensure_project(&cx, &pool, &human_key).await
            }) {
                Outcome::Ok(p) => p,
                other => panic!("ensure_project failed: {other:?}"),
            },
        );
        let project_id = project.id.expect("project id");
        let mut agent_ids = Vec::new();
        for name in ["BlueLake", "GreenStone"] {
            let agent = match fastmcp_core::block_on(async {
                queries::register_agent(
                    &cx, &pool, project_id, name, "test", "test", None, None, None,
                )
                .await
            }) {
                Outcome::Ok(a) => a,
                other => panic!("register_agent failed: {other:?}"),
            };
            agent_ids.push(agent.id.expect("agent id"));
        }
        let (sender_id, recipient_id) = (agent_ids[0], agent_ids[1]);

        let day_us: i64 = 86_400 * 1_000_000;
        let now = now_micros();
        let old_ts = now - 40 * day_us;
        let read_ts = now - day_us;
        let seed_conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
            .expect("open seed conn");
        // Message 1: old + read by its only recipient → age/receipt eligible,
        // but its archive has not survived and must be repaired before pruning.
        // Message 2: old + unread → must survive any prune.
        for (id, read_expr) in [(9001_i64, format!("{read_ts}")), (9002, "NULL".to_string())] {
            seed_conn
                .execute_raw(&format!(
                    "INSERT INTO messages \
                     (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments, archive_metadata_json) \
                     VALUES ({id}, {project_id}, {sender_id}, 'ret', 's{id}', 'b', 'normal', 0, {old_ts}, '[]', '{{}}')"
                ))
                .expect("insert message");
            seed_conn
                .execute_raw(&format!(
                    "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts) \
                     VALUES ({id}, {recipient_id}, 'to', {read_expr}, NULL)"
                ))
                .expect("insert recipient");
        }
        drop(seed_conn);

        // Knob off + report enabled: counts age/receipt eligibility without deletion.
        let mut config = Config {
            database_url: pool_config.database_url,
            storage_root,
            retention_report_enabled: true,
            retention_max_age_days: 30,
            messages_retention_days: 0,
            ..Config::default()
        };
        let would_prune = message_retention_would_prune(&config, &pool).expect("would-prune count");
        assert_eq!(would_prune, 1, "only the settled old message is eligible");

        let mut cursor = ArchivePruneCursor::default();
        run_message_retention_phase(&config, &pool, &mut cursor);
        let check_conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
            .expect("open check conn");
        let count = check_conn
            .query_sync("SELECT COUNT(*) AS c FROM messages", &[])
            .expect("count messages");
        assert_eq!(
            count[0].get_named::<i64>("c").unwrap(),
            2,
            "report-only mode must not delete"
        );
        drop(check_conn);

        // Knob on cannot delete a DB-only message after a lost archive write.
        config.messages_retention_days = 30;
        let deferred = message_retention_prune(&config, &pool, &mut cursor).unwrap();
        assert_eq!(deferred.pruned.deleted_messages, 0);
        assert_eq!(deferred.deferred, 1);
        let repaired = message_archive_reconcile::reconcile_message_batch(
            &cx,
            &pool,
            &config,
            &mut ReconcileCursor::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(repaired.repaired, 2);
        assert_eq!(repaired.deferred, 0);

        // Once real archive repair commits every copy, the settled message is
        // pruned while the unread message remains in the live mailbox.
        run_message_retention_phase(&config, &pool, &mut cursor);
        let check_conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
            .expect("reopen check conn");
        let rows = check_conn
            .query_sync("SELECT id FROM messages ORDER BY id", &[])
            .expect("list messages");
        let ids: Vec<i64> = rows
            .iter()
            .filter_map(|r| r.get_named::<i64>("id").ok())
            .collect();
        assert_eq!(
            ids,
            vec![9002],
            "unread message survives; settled one is pruned"
        );
        let orphans = check_conn
            .query_sync(
                "SELECT COUNT(*) AS c FROM message_recipients r \
                 LEFT JOIN messages m ON m.id = r.message_id WHERE m.id IS NULL",
                &[],
            )
            .expect("count orphan recipients");
        assert_eq!(orphans[0].get_named::<i64>("c").unwrap(), 0);
    }

    // ── br-3h13: Additional retention.rs test coverage ──────────────

    #[test]
    fn should_ignore_whitespace_in_patterns() {
        let patterns = vec!["  demo  ".to_string()];
        assert!(should_ignore("demo", &patterns));
    }

    #[test]
    fn should_ignore_empty_pattern_skipped() {
        let patterns = vec![String::new(), "   ".to_string()];
        assert!(!should_ignore("anything", &patterns));
    }

    #[test]
    fn dir_size_nested_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("level1").join("level2");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(tmp.path().join("root.txt"), "abc").unwrap(); // 3 bytes
        std::fs::write(sub.join("nested.txt"), "defgh").unwrap(); // 5 bytes
        let size = dir_size(tmp.path());
        assert_eq!(size, 8);
    }

    #[test]
    fn dir_size_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(dir_size(tmp.path()), 0);
    }

    #[cfg(unix)]
    #[test]
    fn dir_size_skips_symlink_root_directory() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("payload.bin"), vec![0u8; 64]).unwrap();
        let linked = tmp.path().join("linked");
        symlink(&real, &linked).unwrap();

        assert_eq!(dir_size(&linked), 0);
    }

    #[cfg(unix)]
    #[test]
    fn retention_cycle_skips_symlinked_storage_root_prefix() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let real_storage = tmp.path().join("real-storage");
        let project_dir = real_storage.join("projects").join("demo");
        std::fs::create_dir_all(project_dir.join("attachments")).unwrap();
        std::fs::create_dir_all(project_dir.join("agents/RedFox/inbox")).unwrap();
        std::fs::write(project_dir.join("attachments/blob.bin"), vec![0u8; 32]).unwrap();
        std::fs::write(project_dir.join("agents/RedFox/inbox/msg.md"), "message").unwrap();

        let linked_storage = tmp.path().join("linked-storage");
        symlink(&real_storage, &linked_storage).unwrap();

        let config = Config {
            storage_root: linked_storage,
            retention_report_enabled: true,
            quota_enabled: true,
            ..Config::default()
        };

        let report = run_retention_cycle(&config).unwrap();
        assert_eq!(report.projects_scanned, 0);
        assert_eq!(report.total_attachment_bytes, 0);
        assert_eq!(report.total_inbox_count, 0);
    }

    #[test]
    fn count_inbox_files_no_agents() {
        let tmp = tempfile::tempdir().unwrap();
        // agents_dir exists but empty
        assert_eq!(count_inbox_files(tmp.path()), 0);
    }

    #[test]
    fn count_inbox_files_multiple_agents() {
        let tmp = tempfile::tempdir().unwrap();
        let agent1 = tmp.path().join("RedFox").join("inbox");
        let agent2 = tmp.path().join("BlueBear").join("inbox");
        std::fs::create_dir_all(&agent1).unwrap();
        std::fs::create_dir_all(&agent2).unwrap();
        std::fs::write(agent1.join("a.md"), "msg").unwrap();
        std::fs::write(agent1.join("b.md"), "msg").unwrap();
        std::fs::write(agent2.join("c.md"), "msg").unwrap();
        assert_eq!(count_inbox_files(tmp.path()), 3);
    }

    #[cfg(unix)]
    #[test]
    fn count_inbox_files_skips_symlinked_agent_directory() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let real_agent = tmp.path().join("real-agent").join("inbox");
        std::fs::create_dir_all(&real_agent).unwrap();
        std::fs::write(real_agent.join("msg.md"), "msg").unwrap();

        let scan_root = tmp.path().join("agents");
        std::fs::create_dir_all(&scan_root).unwrap();
        symlink(
            tmp.path().join("real-agent"),
            scan_root.join("linked-agent"),
        )
        .unwrap();

        assert_eq!(count_inbox_files(&scan_root), 0);
    }

    #[test]
    fn count_md_files_recursive_ignores_non_md() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.md"), "x").unwrap();
        std::fs::write(tmp.path().join("b.txt"), "x").unwrap();
        std::fs::write(tmp.path().join("c.json"), "x").unwrap();
        assert_eq!(count_md_files_recursive(tmp.path()), 1);
    }

    #[test]
    fn count_old_messages_no_old_files() {
        let tmp = tempfile::tempdir().unwrap();
        let inbox = tmp.path().join("Agent").join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(inbox.join("fresh.md"), "new").unwrap();
        // max_age_days = 365000 (~1000 years), so nothing should be old
        assert_eq!(count_old_messages(tmp.path(), 365_000), 0);
    }

    #[test]
    fn count_old_messages_nonexistent_dir() {
        assert_eq!(count_old_messages(Path::new("/nonexistent"), 30), 0);
    }

    #[test]
    fn count_old_messages_extreme_age_is_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let inbox = tmp.path().join("Agent").join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(inbox.join("fresh.md"), "new").unwrap();

        assert_eq!(count_old_messages(tmp.path(), u64::MAX), 0);
    }

    #[test]
    fn retention_cycle_with_ignored_project() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("projects").join("test-proj");
        std::fs::create_dir_all(&project).unwrap();

        let mut config = Config::from_env();
        config.storage_root = tmp.path().to_path_buf();
        config.retention_report_enabled = true;
        config.retention_ignore_project_patterns = vec!["test*".to_string()];

        let report = run_retention_cycle(&config).unwrap();
        assert_eq!(
            report.projects_scanned, 0,
            "ignored project should not be scanned"
        );
    }

    #[test]
    fn retention_cycle_inbox_quota_exceeded() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("projects").join("big-proj");
        let inbox = project.join("agents").join("Fox").join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        for i in 0..5 {
            std::fs::write(inbox.join(format!("msg{i}.md")), "hi").unwrap();
        }

        let mut config = Config::from_env();
        config.storage_root = tmp.path().to_path_buf();
        config.quota_enabled = true;
        config.quota_inbox_limit_count = 2; // Low limit
        config.quota_attachments_limit_bytes = 0; // Disabled

        let report = run_retention_cycle(&config).unwrap();
        assert_eq!(report.total_inbox_count, 5);
        assert_eq!(report.warnings, 1, "inbox quota should be exceeded");
    }

    #[test]
    fn retention_cycle_multiple_projects() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["proj-a", "proj-b", "proj-c"] {
            let proj = tmp.path().join("projects").join(name);
            std::fs::create_dir_all(proj.join("attachments")).unwrap();
        }

        let mut config = Config::from_env();
        config.storage_root = tmp.path().to_path_buf();
        config.retention_report_enabled = true;

        let report = run_retention_cycle(&config).unwrap();
        assert_eq!(report.projects_scanned, 3);
    }

    #[test]
    fn artifact_retention_report_inventories_roots_without_deleting() {
        let repo = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();

        let test_artifacts = repo.path().join("tests").join("artifacts").join("perf");
        let cli_artifacts = repo
            .path()
            .join("crates")
            .join("mcp-agent-mail-cli")
            .join("tests")
            .join("artifacts");
        let doctor_reports = storage.path().join("doctor").join("reports");
        let attachments = storage
            .path()
            .join("projects")
            .join("demo-project")
            .join("attachments");
        std::fs::create_dir_all(&test_artifacts).unwrap();
        std::fs::create_dir_all(&cli_artifacts).unwrap();
        std::fs::create_dir_all(&doctor_reports).unwrap();
        std::fs::create_dir_all(&attachments).unwrap();

        let perf_report = test_artifacts.join("report.json");
        let cli_report = cli_artifacts.join("failure_context.json");
        let doctor_report = doctor_reports.join("doctor.json");
        let attachment = attachments.join("payload.bin");
        std::fs::write(&perf_report, "perf").unwrap();
        std::fs::write(&cli_report, "cli").unwrap();
        std::fs::write(&doctor_report, "doctor").unwrap();
        std::fs::write(&attachment, vec![0u8; 16]).unwrap();

        let config = Config {
            storage_root: storage.path().to_path_buf(),
            ..Config::default()
        };
        let report = artifact_retention_report(&config, repo.path(), 4);

        assert_eq!(report.schema_version, ARTIFACT_REPORT_SCHEMA_VERSION);
        assert!(report.totals.total_bytes >= 29);
        assert!(report.totals.total_files >= 4);
        assert!(
            report
                .roots
                .iter()
                .any(|root| root.name == "tests_artifacts"
                    && root.retention_class == "test_evidence"
                    && root.bytes == 4)
        );
        assert!(
            report
                .roots
                .iter()
                .any(|root| root.name == "project_attachments:demo-project"
                    && root.retention_class == "mail_attachment_evidence"
                    && root.bytes == 16)
        );

        assert!(
            perf_report.exists(),
            "inventory must not delete perf report"
        );
        assert!(
            cli_report.exists(),
            "inventory must not delete failure context"
        );
        assert!(
            doctor_report.exists(),
            "inventory must not delete doctor report"
        );
        assert!(attachment.exists(), "inventory must not delete attachment");
        assert!(
            report
                .safe_remediation
                .iter()
                .any(|line| line.contains("No automatic deletion"))
        );
    }

    #[test]
    fn artifact_retention_report_limits_largest_roots() {
        let repo = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("tests").join("artifacts")).unwrap();
        std::fs::create_dir_all(repo.path().join("refactor").join("artifacts")).unwrap();
        std::fs::write(
            repo.path()
                .join("tests")
                .join("artifacts")
                .join("small.json"),
            vec![0u8; 3],
        )
        .unwrap();
        std::fs::write(
            repo.path()
                .join("refactor")
                .join("artifacts")
                .join("large.md"),
            vec![0u8; 9],
        )
        .unwrap();

        let config = Config {
            storage_root: storage.path().to_path_buf(),
            ..Config::default()
        };
        let report = artifact_retention_report(&config, repo.path(), 1);

        assert_eq!(report.largest_roots.len(), 1);
        assert_eq!(report.largest_roots[0].name, "refactor_artifacts");
        assert_eq!(report.largest_roots[0].bytes, 9);
    }
}

#[cfg(test)]
mod source_admission_tests {
    use super::*;

    fn config(root: &Path) -> Config {
        Config {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                &root.join("mail.sqlite3"),
            ),
            storage_root: root.join("archive"),
            ..Default::default()
        }
    }

    #[test]
    fn critical_pressure_never_opens_the_maintenance_source() {
        let scratch = tempfile::tempdir().expect("isolated source");
        let config = config(scratch.path());
        let critical = mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64();
        for pressure in [critical, critical.saturating_add(1), u64::MAX] {
            for _ in 0..3 {
                assert!(create_retention_pool_if_admitted(&config, pressure).is_none());
                assert_eq!(
                    std::fs::read_dir(scratch.path())
                        .expect("source directory")
                        .count(),
                    0,
                    "a pressure pause must not create a database, sidecar, or archive"
                );
            }
        }
    }

    #[test]
    fn maintenance_source_admission_resumes_after_pressure_clears() {
        let scratch = tempfile::tempdir().expect("isolated source");
        let config = config(scratch.path());
        let critical = mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64();
        assert!(critical > 0);
        // Production initializes the schema before starting maintenance.
        // Exercise real checkout and SQL, not only a lazy pool constructor.
        let startup_config = DbPoolConfig {
            database_url: config.database_url.clone(),
            storage_root: Some(config.storage_root.clone()),
            min_connections: 1,
            max_connections: 1,
            warmup_connections: 0,
            run_migrations: true,
            ..Default::default()
        };
        let startup = create_pool(&startup_config).expect("runtime source");
        let cx = Cx::for_testing();
        let initialized = block_on(startup.acquire(&cx))
            .into_result()
            .expect("initialize runtime source");
        initialized
            .query_sync("SELECT COUNT(*) AS c FROM messages", &[])
            .expect("startup migrations completed");
        drop(initialized);

        assert!(create_retention_pool_if_admitted(&config, critical).is_none());
        for pressure in [critical - 1, 0] {
            let admitted = create_retention_pool_if_admitted(&config, pressure)
                .expect("noncritical pressure admits a source attempt")
                .expect("ordinary maintenance source opens after recovery");
            let connection = block_on(admitted.acquire(&cx))
                .into_result()
                .expect("maintenance checkout after pressure clears");
            let rows = connection
                .query_sync("SELECT COUNT(*) AS c FROM messages", &[])
                .expect("maintenance reads initialized source");
            assert_eq!(rows[0].get_named::<i64>("c").unwrap(), 0);
            assert!(scratch.path().join("mail.sqlite3").is_file());
        }
    }

    #[test]
    fn admitted_source_errors_are_not_reported_as_resource_pauses() {
        let scratch = tempfile::tempdir().expect("isolated source");
        let obstruction = scratch.path().join("not-a-directory");
        std::fs::write(&obstruction, b"preserve this file").expect("source obstruction");
        let config = config(&obstruction);
        let result = create_retention_pool_if_admitted(&config, 0)
            .expect("noncritical pressure must attempt ordinary source admission");
        assert!(
            result.is_err(),
            "an invalid source must remain a real error"
        );
        assert_eq!(std::fs::read(&obstruction).unwrap(), b"preserve this file");
    }
}
