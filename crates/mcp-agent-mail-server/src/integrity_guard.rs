//! Background worker for continuous `SQLite` integrity checking and recovery.
//!
//! Startup probes catch corruption at boot, but long-running sessions can still
//! encounter driver-level failures later. This worker adds runtime protection:
//!
//! - periodic quick integrity checks
//! - periodic full integrity checks (configurable)
//! - proactive backup refresh on healthy cycles
//! - diagnostic surfacing for recoverable failures without mutating the live DB

#![forbid(unsafe_code)]

#[path = "integrity_guard_backup_budget.rs"]
mod backup_budget;
#[cfg(unix)]
#[path = "integrity_guard_backup_journal.rs"]
mod backup_journal;
#[path = "integrity_guard_pool.rs"]
mod pool_admission;
#[path = "integrity_guard_schedule.rs"]
mod schedule;

pub use backup_budget::Admission as BackupParentAdmission;
#[cfg(all(test, unix))]
pub use backup_budget::with_admission as with_backup_parent_admission;
use schedule::{AutomaticBackupSchedule, BackupCompletion, BackupKind, FullVerificationGate};

use mcp_agent_mail_core::Config;
use mcp_agent_mail_core::disk::is_sqlite_memory_database_url;
#[cfg(test)]
use mcp_agent_mail_db::DbPoolConfig;
use mcp_agent_mail_db::{DbPool, is_corruption_error_message, is_sqlite_recovery_error_message};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static SKIP_NEXT_QUICK_CYCLE: AtomicBool = AtomicBool::new(false);
static SKIP_NEXT_PROACTIVE_BACKUP: AtomicBool = AtomicBool::new(false);
static WORKER: std::sync::LazyLock<Mutex<Option<std::thread::JoinHandle<()>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));
static ROTATION_CONTINUATIONS: std::sync::LazyLock<
    Mutex<std::collections::BTreeMap<PathBuf, Instant>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::BTreeMap::new()));
const ROTATION_CONTINUATION_MIN_REST: Duration = Duration::from_secs(5);

#[cfg(test)]
const DEFAULT_QUICK_CHECK_INTERVAL_SECS: u64 = 300;
const MIN_FULL_CHECK_INTERVAL_SECS: u64 = 3600;
const RECOVERY_MIN_INTERVAL_SECS: u64 = 30;
const BACKUP_MAX_AGE_SECS: u64 = 3600;
/// GH#288: how often an UNCHANGED standing defect is re-warned. Between
/// re-warns, repeat observations log at debug so journal-based alerting sees
/// the transition, a low-cadence "still standing" reminder, and nothing else.
const STANDING_DEFECT_REWARN_INTERVAL_SECS: u64 = 6 * 3600;

/// GH#288: per-phase memory of the last integrity defect the guard warned
/// about, so an unchanged standing condition is logged as a transition plus a
/// low-cadence reminder instead of an identical WARN pair every cycle for
/// days (~23x/day in the field report).
#[derive(Default)]
struct StandingDefectLog {
    entries: std::collections::HashMap<String, StandingDefectEntry>,
}

struct StandingDefectEntry {
    fingerprint: u64,
    first_seen_unix: i64,
    last_warn: Instant,
    observations: u64,
}

impl StandingDefectLog {
    /// Record one observation of `(phase, error_message)`. Returns
    /// `Some(reminder)` when the caller should WARN — either a fresh/changed
    /// defect (`observations == 1`) or the periodic reminder for a standing
    /// one — and `None` when the observation should stay at debug.
    fn observe(&mut self, phase: &str, error_message: &str) -> Option<StandingDefectVerdict> {
        let fingerprint = defect_fingerprint(phase, error_message);
        let now_unix = unix_now_seconds();
        match self.entries.get_mut(phase) {
            Some(entry) if entry.fingerprint == fingerprint => {
                entry.observations += 1;
                if entry.last_warn.elapsed()
                    >= Duration::from_secs(STANDING_DEFECT_REWARN_INTERVAL_SECS)
                {
                    entry.last_warn = Instant::now();
                    Some(StandingDefectVerdict {
                        new_detection: false,
                        first_seen_unix: entry.first_seen_unix,
                        observations: entry.observations,
                    })
                } else {
                    None
                }
            }
            _ => {
                self.entries.insert(
                    phase.to_string(),
                    StandingDefectEntry {
                        fingerprint,
                        first_seen_unix: now_unix,
                        last_warn: Instant::now(),
                        observations: 1,
                    },
                );
                Some(StandingDefectVerdict {
                    new_detection: true,
                    first_seen_unix: now_unix,
                    observations: 1,
                })
            }
        }
    }

    /// A passing cycle for `phase` clears its standing defect, so any later
    /// recurrence logs as a fresh transition again.
    fn clear(&mut self, phase: &str) {
        self.entries.remove(phase);
    }
}

struct StandingDefectVerdict {
    new_detection: bool,
    first_seen_unix: i64,
    observations: u64,
}

fn defect_fingerprint(phase: &str, error_message: &str) -> u64 {
    use std::hash::{Hash, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    phase.hash(&mut hasher);
    error_message.hash(&mut hasher);
    hasher.finish()
}

fn unix_now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// GH#288: when the recovery path the guard's message promises is recorded as
/// failing by the durable recovery breaker, say so instead of promising it.
fn recovery_availability_note(sqlite_path: &Path) -> String {
    match mcp_agent_mail_db::recovery_breaker::load(sqlite_path) {
        Ok(Some(state)) if state.tripped || state.consecutive_failures > 0 => format!(
            "recovery unavailable: recovery breaker recorded {} reconstruct failure(s) \
             (tripped={}) at unix {}: {}",
            state.consecutive_failures,
            state.tripped,
            state.last_failure_unix,
            state.last_failure_reason
        ),
        _ => "the query-path recovery flow will trigger an admission-controlled reconstruct \
              on the next corrupt-verdict read"
            .to_string(),
    }
}

#[inline]
fn quick_check_interval(config: &Config) -> Duration {
    Duration::from_secs(config.integrity_quick_check_interval_seconds.max(1))
}

#[inline]
fn full_check_interval(config: &Config) -> Option<Duration> {
    if config.integrity_check_interval_hours == 0 {
        return None;
    }
    let secs = config
        .integrity_check_interval_hours
        .saturating_mul(3600)
        .max(MIN_FULL_CHECK_INTERVAL_SECS);
    Some(Duration::from_secs(secs))
}

fn full_check_due(
    config: &Config,
    interval: Option<Duration>,
    last_full_attempt: Option<Instant>,
) -> bool {
    let Some(interval) = interval else {
        return false;
    };
    if let Some(last_full_attempt) = last_full_attempt {
        return last_full_attempt.elapsed() >= interval;
    }
    mcp_agent_mail_db::is_full_check_due(config.integrity_check_interval_hours)
}

/// Tell the guard that startup already ran an integrity probe.
///
/// Used by HTTP/TUI startup to avoid immediately repeating the same quick-check
/// in the background worker before the first interval elapses.
pub fn note_startup_integrity_probe_completed() {
    SKIP_NEXT_QUICK_CYCLE.store(true, Ordering::Release);
}

/// Whether a startup probe was noted since the last call; clears the note.
#[cfg(test)]
pub fn take_startup_probe_note_for_test() -> bool {
    SKIP_NEXT_QUICK_CYCLE.swap(false, Ordering::AcqRel)
}

/// Skip the next automatic backup refresh, including a due verified snapshot,
/// while still performing the integrity guard's health checks.
pub fn defer_next_proactive_backup() {
    SKIP_NEXT_PROACTIVE_BACKUP.store(true, Ordering::Release);
}

fn take_deferred_proactive_backup() -> bool {
    SKIP_NEXT_PROACTIVE_BACKUP.swap(false, Ordering::AcqRel)
}

fn resolve_integrity_guard_sqlite_path(config: &Config) -> Option<PathBuf> {
    crate::resolve_server_database_url_sqlite_path(&config.database_url)
}

/// Whether the guard runs for `config`, and so refreshes the proactive
/// `.bak`. Published in the ws-state config so `am doctor health` judges a
/// backup's age by the server's settings, not the CLI's environment.
#[must_use]
pub fn enabled_for(config: &Config) -> bool {
    config.integrity_guard_enabled && !is_sqlite_memory_database_url(&config.database_url)
}

pub fn start(config: &Config) {
    if !enabled_for(config) {
        return;
    }

    let Some(sqlite_path) = resolve_integrity_guard_sqlite_path(config) else {
        tracing::warn!(
            database_url = %config.database_url,
            "integrity guard disabled: failed to resolve sqlite path from DATABASE_URL"
        );
        return;
    };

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
            .name("integrity-guard".into())
            .stack_size(mcp_agent_mail_core::worker_stack_size())
            .spawn(move || monitor_loop(&config, &sqlite_path))
        {
            Ok(handle) => {
                *worker = Some(handle);
            }
            Err(err) => {
                drop(worker);
                tracing::warn!(
                    error = %err,
                    "failed to spawn integrity guard worker; continuing without integrity background scans"
                );
                return;
            }
        }
    }
    drop(worker);
}

/// Notify the sleeper before another service's join can delay shutdown.
pub fn request_shutdown() {
    let _worker = WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    SHUTDOWN.store(true, Ordering::Release);
}

pub fn shutdown() {
    let mut worker = WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    SHUTDOWN.store(true, Ordering::Release);
    if let Some(handle) = worker.take() {
        let _ = handle.join();
    }
}

fn monitor_loop(config: &Config, sqlite_path: &Path) {
    let quick_every = quick_check_interval(config);
    let full_every = full_check_interval(config);
    let storage_root = config.storage_root.clone();

    // A transient source-open failure must not permanently remove periodic
    // integrity checks and backups. Retry inside this owned thread; construct
    // the verification and maintenance schedules only once admission succeeds.
    let Some(mut pool) = pool_admission::open(config, &SHUTDOWN, wait_for_next_cycle) else {
        return;
    };

    tracing::info!(
        quick_interval_secs = quick_every.as_secs(),
        full_interval_secs = full_every.map_or(0, |d| d.as_secs()),
        "integrity guard worker started"
    );

    let mut last_full_attempt: Option<Instant> = None;
    let mut last_recovery_attempt: Option<Instant> = None;
    let mut verification_gate = FullVerificationGate::default();
    let mut backup_schedule = AutomaticBackupSchedule::default();
    // GH#288: transition-aware defect logging (fingerprint + backoff).
    let mut standing_defects = StandingDefectLog::default();
    // Bead K4: seed the maintenance schedule at "now" so the first checkpoint /
    // analyze / vacuum fires only after one full interval — never a heavy
    // startup VACUUM storm. These live on the integrity-guard worker thread, so
    // maintenance always runs off the request/dispatch hot path.
    let maintenance_start = Instant::now();
    let mut last_checkpoint: Option<Instant> = Some(maintenance_start);
    let mut last_analyze: Option<Instant> = Some(maintenance_start);
    let mut last_vacuum: Option<Instant> = Some(maintenance_start);
    let mut last_atc_retention: Option<Instant> = Some(maintenance_start);
    let mut last_doctor_retention: Option<Instant> = Some(maintenance_start);
    let mut skip_first_quick_cycle = SKIP_NEXT_QUICK_CYCLE.swap(false, Ordering::AcqRel);

    // Skipping the boot probe must not disable this worker or secretly move
    // the same expensive probe onto the startup background path. Its first
    // real cycle is due one normal quick-check interval after worker startup.
    let initial_delay = if config.integrity_check_on_startup {
        Duration::ZERO
    } else {
        skip_first_quick_cycle = false;
        quick_every
    };
    let first_due_us = u64::try_from(mcp_agent_mail_db::now_micros())
        .unwrap_or(0)
        .saturating_add(u64::try_from(initial_delay.as_micros()).unwrap_or(u64::MAX));
    mcp_agent_mail_core::global_metrics()
        .db
        .integrity_guard_first_check_due_us
        .set(first_due_us);
    let _schedule = IntegrityGuardSchedule;
    tracing::info!(
        startup_check_enabled = config.integrity_check_on_startup,
        first_check_due_us = first_due_us,
        "integrity guard scheduled its first background cycle"
    );
    if !wait_for_next_cycle(initial_delay) {
        return;
    }

    loop {
        if SHUTDOWN.load(Ordering::Acquire) {
            tracing::info!("integrity guard worker shutting down");
            return;
        }

        // A recovery closes every old pool shape. Re-admit this worker's
        // source without restarting its verification, backup or maintenance
        // schedules. No previous-generation startup skip can authorize it.
        if !pool_admission::ensure_current(
            config,
            &SHUTDOWN,
            &mut pool,
            &mut verification_gate,
            &mut skip_first_quick_cycle,
            wait_for_next_cycle,
        ) {
            return;
        }

        let skipped_quick_cycle = skip_first_quick_cycle;
        let quick_cycle_passed = if skip_first_quick_cycle {
            skip_first_quick_cycle = false;
            tracing::debug!(
                "integrity guard: skipped immediate quick cycle (startup probe already executed)"
            );
            true
        } else {
            run_quick_cycle(
                &pool,
                sqlite_path,
                &storage_root,
                &mut last_recovery_attempt,
                &mut standing_defects,
            )
        };

        // Quick checks never discharge a failed full verification. Include
        // failures observed elsewhere in this process, as well as the worker's
        // own sticky gate (which also covers unavailable cross-count evidence).
        let full_due = full_check_due(config, full_every, last_full_attempt)
            || mcp_agent_mail_db::corruption_circuit_breaker().is_tripped()
            || mcp_agent_mail_db::integrity::integrity_metrics().last_full_check_outcome
                == mcp_agent_mail_db::integrity::IntegrityCheckOutcome::Failed;
        let probes_passed = run_live_integrity_followups(
            &pool,
            quick_cycle_passed,
            full_due,
            &mut verification_gate,
            Instant::now,
            || {
                let passed = run_full_cycle(
                    &pool,
                    sqlite_path,
                    &storage_root,
                    &mut last_recovery_attempt,
                    &mut standing_defects,
                );
                last_full_attempt = Some(Instant::now());
                passed
            },
            |full_completed| {
                if full_completed {
                    backup_schedule.request_verified();
                }
                if SHUTDOWN.load(Ordering::Acquire)
                    || mcp_agent_mail_db::corruption_circuit_breaker().is_tripped()
                {
                    return false;
                }
                // Both backup entry points are now downstream of every due
                // integrity check and share one retry budget. Prefer a pending
                // verified snapshot instead of creating two copies this cycle.
                if full_completed || !skipped_quick_cycle {
                    if take_deferred_proactive_backup() {
                        tracing::debug!("integrity guard: deferred automatic backup refresh");
                    } else if !run_automatic_backup(
                        &pool,
                        &config.storage_root,
                        &mut backup_schedule,
                    ) {
                        return false;
                    }
                }
                if mcp_agent_mail_db::corruption_circuit_breaker().is_tripped()
                    || mcp_agent_mail_db::integrity::integrity_metrics().last_full_check_outcome
                        == mcp_agent_mail_db::integrity::IntegrityCheckOutcome::Failed
                {
                    return false;
                }
                run_archive_drift_cycle(sqlite_path, &storage_root, full_completed);
                if SHUTDOWN.load(Ordering::Acquire)
                    || pool.is_closed()
                    || mcp_agent_mail_db::corruption_circuit_breaker().is_tripped()
                {
                    return false;
                }
                // Bead K4: bounded SQLite maintenance (checkpoint / analyze /
                // vacuum / journal_size_limit) on independent cadences, off
                // the hot path. Never run it after a failed integrity verdict.
                run_db_maintenance_cycle(
                    &pool,
                    config,
                    sqlite_path,
                    Instant::now(),
                    &mut last_checkpoint,
                    &mut last_analyze,
                    &mut last_vacuum,
                    &mut last_atc_retention,
                    &mut last_doctor_retention,
                );
                true
            },
        );
        if !probes_passed {
            tracing::debug!(
                "integrity guard: full evidence remains required before mutating followups"
            );
        }

        let keep_running = if probes_passed {
            wait_for_next_cycle_with_retention(quick_every, &storage_root, &pool)
        } else {
            wait_for_next_cycle(quick_every)
        };
        if !keep_running {
            return;
        }
    }
}

/// A stopped or failed worker must not leave a promised future check in health.
struct IntegrityGuardSchedule;

impl Drop for IntegrityGuardSchedule {
    fn drop(&mut self) {
        mcp_agent_mail_core::global_metrics()
            .db
            .integrity_guard_first_check_due_us
            .set(0);
    }
}

fn wait_for_next_cycle(mut remaining: Duration) -> bool {
    while !remaining.is_zero() {
        if SHUTDOWN.load(Ordering::Acquire) {
            tracing::info!("integrity guard worker shutting down");
            return false;
        }
        let chunk = remaining.min(Duration::from_secs(1));
        std::thread::sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
    !SHUTDOWN.load(Ordering::Acquire)
}

fn next_rotation_continuation(primary: &Path) -> Option<Instant> {
    ROTATION_CONTINUATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(primary)
        .copied()
}

fn record_rotation_continuation(
    primary: &Path,
    result: &std::io::Result<crate::backup_rotation::RotateReport>,
    elapsed: Duration,
    completed: Instant,
) {
    let continue_work = result.as_ref().is_ok_and(|report| {
        report.work_deferred()
            && !report.admission_refused
            && !report.inventory_incomplete
            && (report.failures.is_empty()
                || report.evicted() > 0
                || report.empty_directories_deleted > 0)
    });
    let mut pending = ROTATION_CONTINUATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pending.remove(primary);
    if continue_work {
        // Rest starts after completion, including an oversized verification.
        // This targets at most 10% wall-time duty for continuation work.
        let rest = elapsed
            .saturating_mul(9)
            .max(ROTATION_CONTINUATION_MIN_REST);
        if let Some(due) = completed.checked_add(rest) {
            if pending.len() >= 128 {
                pending.pop_first();
            }
            pending.insert(primary.to_path_buf(), due);
        }
    }
}

fn run_rotation_continuation_if_due(
    primary: &Path,
    now: Instant,
    integrity_allows_work: bool,
    shutdown: bool,
    rotate: impl FnOnce() -> std::io::Result<crate::backup_rotation::RotateReport>,
) -> bool {
    if shutdown || !integrity_allows_work {
        return false;
    }
    {
        let mut pending = ROTATION_CONTINUATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.get(primary).is_none_or(|due| *due > now) {
            return false;
        }
        pending.remove(primary);
    }
    match rotate() {
        Ok(report) => report_backup_rotation(&report, "bounded background continuation"),
        Err(error) => {
            tracing::warn!(%error, "background backup retention refused; ordinary retry pacing remains in effect");
        }
    }
    true
}

/// Drain already admitted cleanup work between normal integrity cycles. This
/// path never calls an exporter, changes the publication retry window, or runs
/// extra live-database probes. Every slice reacquires filesystem/snapshot
/// authority; no lock is held during its mandatory rest.
fn wait_for_next_cycle_with_retention(
    duration: Duration,
    storage_root: &Path,
    pool: &DbPool,
) -> bool {
    let Some(next_probe) = Instant::now().checked_add(duration) else {
        return wait_for_next_cycle(duration);
    };
    let primary = Path::new(pool.sqlite_path());
    let allowed = || {
        !pool.is_closed()
            && !mcp_agent_mail_db::corruption_circuit_breaker().is_tripped()
            && mcp_agent_mail_db::integrity::integrity_metrics().last_full_check_outcome
                != mcp_agent_mail_db::integrity::IntegrityCheckOutcome::Failed
    };
    loop {
        let now = Instant::now();
        if now >= next_probe || SHUTDOWN.load(Ordering::Acquire) {
            return !SHUTDOWN.load(Ordering::Acquire);
        }
        let Some(next_rotation) = next_rotation_continuation(primary).filter(|_| allowed()) else {
            return wait_for_next_cycle(next_probe.saturating_duration_since(now));
        };
        if !wait_for_next_cycle(next_rotation.min(next_probe).saturating_duration_since(now)) {
            return false;
        }
        if Instant::now() >= next_probe {
            return true;
        }
        run_rotation_continuation_if_due(
            primary,
            Instant::now(),
            allowed(),
            SHUTDOWN.load(Ordering::Acquire),
            || {
                PeriodicBackupPolicy::new(
                    storage_root,
                    crate::backup_rotation::resolved_keep_per_kind(),
                )
                .rotate(primary, None)
            },
        );
    }
}

/// A probe's result belongs to the engine that produced it. A recovery can
/// retire that engine between phases; never turn its old result (including a
/// skipped quick probe) into permission for backup or maintenance work.
fn run_live_integrity_followups<F, M, C>(
    pool: &DbPool,
    quick_cycle_passed: bool,
    full_due: bool,
    gate: &mut FullVerificationGate,
    clock: C,
    run_full: F,
    run_followups: M,
) -> bool
where
    F: FnOnce() -> bool,
    M: FnOnce(bool) -> bool,
    C: Fn() -> Instant,
{
    run_integrity_followups(
        quick_cycle_passed && !pool.is_closed(),
        full_due,
        gate,
        clock,
        || !pool.is_closed() && run_full() && !pool.is_closed(),
        |full_completed| !pool.is_closed() && run_followups(full_completed),
    )
}

/// Run mutating followups only after all required integrity verdicts pass.
/// A failed full cycle remains terminal on LATER quick cycles as well. Retry
/// pacing never authorizes maintenance by itself. The clock is injected so
/// repeated-cycle and slow-probe interleavings can be exercised without sleeps.
fn run_integrity_followups<F, M, C>(
    quick_cycle_passed: bool,
    full_due: bool,
    gate: &mut FullVerificationGate,
    clock: C,
    run_full: F,
    run_followups: M,
) -> bool
where
    F: FnOnce() -> bool,
    M: FnOnce(bool) -> bool,
    C: Fn() -> Instant,
{
    if !quick_cycle_passed {
        gate.require();
        tracing::warn!(
            "integrity guard: skipping full check and database maintenance after failed quick cycle"
        );
        return false;
    }
    if full_due {
        gate.require();
    }
    let full_completed = if gate.is_required() {
        let remaining = gate.retry_remaining(clock());
        if !remaining.is_zero() {
            tracing::debug!(
                retry_after_secs = remaining.as_secs(),
                "integrity guard: failed full verification remains blocking during retry backoff"
            );
            return false;
        }
        let passed = run_full();
        gate.complete(clock(), passed);
        if !passed {
            tracing::warn!(
                "integrity guard: skipping mutating followups until full integrity verification succeeds"
            );
            return false;
        }
        true
    } else {
        false
    };
    if !run_followups(full_completed) {
        // A fresh corruption refusal or an inconclusive snapshot's own live
        // verification can invalidate the evidence after the initial probes.
        gate.require();
        return false;
    }
    true
}

/// Publish hard live-mailbox corruption before logging or retry throttling.
///
/// The pool has already reconciled its probe with the canonical second opinion.
/// Observing raw probe rows here would incorrectly trip on accepted engine
/// disagreements; observing formatted log messages would lose typed evidence.
/// Keep the original result and the breaker's existing edit-blocking policy.
/// Private backup diagnostics and unavailable cross-count probes do not enter
/// this boundary. A successful probe alone never releases an existing refusal.
fn observe_live_integrity_result<T>(
    result: mcp_agent_mail_db::DbResult<T>,
    breaker: &mcp_agent_mail_db::CorruptionCircuitBreaker,
) -> mcp_agent_mail_db::DbResult<T> {
    if let Err(error) = &result {
        breaker.observe_error(error);
    }
    result
}

fn run_quick_cycle(
    pool: &DbPool,
    sqlite_path: &Path,
    storage_root: &Path,
    last_recovery_attempt: &mut Option<Instant>,
    standing_defects: &mut StandingDefectLog,
) -> bool {
    match observe_live_integrity_result(
        pool.run_periodic_integrity_check(),
        mcp_agent_mail_db::corruption_circuit_breaker(),
    ) {
        Ok(_) => {
            standing_defects.clear("quick_check");
            // No backup, checkpoint, or reconciliation here. A due or failed
            // full verification has not authorized those operations yet.
            true
        }
        Err(err) => {
            handle_integrity_error_with_log(
                "quick_check",
                &err.to_string(),
                sqlite_path,
                storage_root,
                last_recovery_attempt,
                standing_defects,
            );
            false
        }
    }
}

fn run_full_cycle(
    pool: &DbPool,
    sqlite_path: &Path,
    storage_root: &Path,
    last_recovery_attempt: &mut Option<Instant>,
    standing_defects: &mut StandingDefectLog,
) -> bool {
    let recovery_check = mcp_agent_mail_db::corruption_circuit_breaker().begin_recovery_check();
    match observe_live_integrity_result(
        pool.run_full_integrity_check(),
        mcp_agent_mail_db::corruption_circuit_breaker(),
    ) {
        Ok(_) => {
            standing_defects.clear("integrity_check");
            tracing::info!("integrity guard: periodic full integrity check passed");
            // GH#214: PRAGMA checks can under-report the index/table desync
            // class (quick_check misses single-row loss; the GH#213 Linux
            // specimen sat green for a full run). Cross-count the hot tables
            // through their index btrees on the same full-check cadence.
            // Runs BEFORE the verified-snapshot capture so a desynced DB is
            // never recorded as last-known-healthy.
            match run_index_table_cross_count(sqlite_path) {
                Ok(None) => {}
                Ok(Some(mismatch)) => {
                    // This is positive corruption evidence, not an unavailable
                    // probe. Publish the same write refusal as a corrupt query.
                    mcp_agent_mail_db::corruption_circuit_breaker()
                        .observe_error(&mcp_agent_mail_db::DbError::Sqlite(mismatch.clone()));
                    handle_integrity_error_with_log(
                        "index_table_cross_count",
                        &mismatch,
                        sqlite_path,
                        storage_root,
                        last_recovery_attempt,
                        standing_defects,
                    );
                    return false;
                }
                Err(error) => {
                    // Unavailable evidence is not proof of corruption, but it
                    // also cannot authorize recovery, snapshots, or maintenance.
                    handle_integrity_error_with_log(
                        "index_table_cross_count_probe",
                        &error,
                        sqlite_path,
                        storage_root,
                        last_recovery_attempt,
                        standing_defects,
                    );
                    return false;
                }
            }
            standing_defects.clear("index_table_cross_count_probe");
            standing_defects.clear("index_table_cross_count");
            if pool.is_closed() || !recovery_check.reset_if_unchanged() {
                tracing::warn!(
                    "integrity guard: source retirement or newer corruption invalidated full-check evidence; retaining write refusal and skipping maintenance"
                );
                return false;
            }
            // Backup publication and archive reconciliation happen only in
            // the followup phase, after the sticky verification gate clears.
            true
        }
        Err(err) => {
            handle_integrity_error_with_log(
                "integrity_check",
                &err.to_string(),
                sqlite_path,
                storage_root,
                last_recovery_attempt,
                standing_defects,
            );
            false
        }
    }
}

/// Execute at most one eligible backup operation. This is the only automatic
/// backup entry point in the guard; explicit operator calls remain unchanged.
fn run_automatic_backup(
    pool: &DbPool,
    storage_root: &Path,
    schedule: &mut AutomaticBackupSchedule,
) -> bool {
    run_automatic_backup_under(
        pool,
        PeriodicBackupPolicy::new(
            storage_root,
            crate::backup_rotation::resolved_keep_per_kind(),
        ),
        schedule,
    )
}

fn run_automatic_backup_under(
    pool: &DbPool,
    retention: PeriodicBackupPolicy<'_>,
    schedule: &mut AutomaticBackupSchedule,
) -> bool {
    let primary = Path::new(pool.sqlite_path());
    run_admitted_backup_with(
        primary,
        schedule,
        Instant::now,
        Some(retention),
        |kind, before_export, admission| {
            publish_automatic_backup(pool, retention, kind, before_export, admission)
        },
    )
}

#[derive(Clone, Copy)]
struct PeriodicBackupPolicy<'a> {
    storage_root: &'a Path,
    keep: usize,
    rotation_budget: Duration,
}

impl<'a> PeriodicBackupPolicy<'a> {
    const fn new(storage_root: &'a Path, keep: usize) -> Self {
        Self {
            storage_root,
            keep,
            rotation_budget: crate::backup_rotation::BACKGROUND_ROTATION_BUDGET,
        }
    }

    fn rotate(
        self,
        primary: &Path,
        admission: Option<&BackupParentAdmission>,
    ) -> std::io::Result<crate::backup_rotation::RotateReport> {
        if primary.as_os_str() == ":memory:" {
            return Ok(crate::backup_rotation::RotateReport::default());
        }
        let started = Instant::now();
        let result = admission.map_or_else(
            || {
                crate::backup_rotation::rotate_storage_backups_in_background(
                    self.storage_root,
                    primary,
                    self.keep,
                    self.rotation_budget,
                )
            },
            |admission| {
                crate::backup_rotation::rotate_storage_backups_with_exporter_lease(
                    self.storage_root,
                    primary,
                    self.keep,
                    admission,
                    self.rotation_budget,
                )
            },
        );
        let completed = Instant::now();
        record_rotation_continuation(
            primary,
            &result,
            completed.saturating_duration_since(started),
            completed,
        );
        result
    }
}

fn publish_automatic_backup(
    pool: &DbPool,
    retention: PeriodicBackupPolicy<'_>,
    kind: BackupKind,
    before_export: &mut dyn FnMut() -> Result<(), String>,
    admission: Option<&BackupParentAdmission>,
) -> Result<bool, String> {
    let result = match kind {
        BackupKind::Proactive => pool
            .create_proactive_backup(Duration::from_secs(BACKUP_MAX_AGE_SECS))
            .map(|path| path.is_some())
            .map_err(|error| error.to_string()),
        BackupKind::Verified => pool
            .create_verified_snapshot_with_export_admission(|| {
                before_export().map_err(mcp_agent_mail_db::DbError::Sqlite)
            })
            .map(|metadata| {
                if let Some(meta) = &metadata {
                    tracing::debug!(
                        snapshot = %meta.snapshot_path,
                        "integrity guard: recorded verified snapshot"
                    );
                }
                metadata.is_some()
            })
            .map_err(|error| error.to_string()),
    };
    // GH#355: reapply retention after successful publication. An attempt that
    // cannot publish must also allow independent reclamation: a headroom
    // refusal below the periodic quota cannot create the stage/count pressure
    // that otherwise retries cleanup. Both exporter leases remain held.
    rotate_after_backup_attempt_with(result, || {
        retention.rotate(Path::new(pool.sqlite_path()), admission)
    })
}

/// Try ordinary admission first, reclaiming a saturated inventory before
/// another export is considered. Unavailable inventory is never a quota
/// failure and cannot authorize the separately reserved repair publication.
fn prepare_periodic_publication(
    primary: &Path,
    policy: PeriodicBackupPolicy<'_>,
    admission: Option<&BackupParentAdmission>,
) -> std::io::Result<()> {
    if primary.as_os_str() == ":memory:" {
        return Ok(());
    }
    if let Some(admission) = admission {
        admission.revalidate_for(primary)?;
    }
    let result = match crate::backup_rotation::admit_periodic_publication(
        policy.storage_root,
        primary,
        policy.keep,
    ) {
        Err(error) if crate::backup_rotation::periodic_publication_budget_exhausted(&error) => {
            let report = policy.rotate(primary, admission)?;
            report_backup_rotation(&report, "before automatic publication");
            if report.admission_refused {
                return Err(std::io::Error::other(
                    "backup retention admission is unavailable; no repair export was reserved, retry after the reported reader, namespace, inventory, or durability failure is resolved",
                ));
            }
            if report.work_deferred() {
                return Err(std::io::Error::other(
                    crate::backup_rotation::RotationWorkDeferred,
                ));
            }
            crate::backup_rotation::admit_periodic_publication(
                policy.storage_root,
                primary,
                policy.keep,
            )
        }
        Err(error) => {
            // An oversized historical inventory can consist entirely of
            // empty native batches. Rotation can safely drain a bounded
            // portion before requiring a complete payload inventory; waiting
            // for admission first would permanently strand that backlog.
            // Preserve this attempt's refusal: independent cleanup does not
            // turn an incomplete inventory into a repair-export allowance.
            #[cfg(unix)]
            rotate_after_backup_admission_refusal(primary, Some(policy), admission);
            Err(error)
        }
        Ok(()) => Ok(()),
    };
    if let Some(admission) = admission {
        admission.revalidate_for(primary)?;
    }
    result
}

/// Retention must prove its own verified replacement, including after an
/// unsuccessful export or live verification. The producer's result grants no
/// deletion authority and is preserved even if independent cleanup refuses.
fn rotate_after_backup_attempt_with(
    result: Result<bool, String>,
    rotate: impl FnOnce() -> std::io::Result<crate::backup_rotation::RotateReport>,
) -> Result<bool, String> {
    let phase = if matches!(&result, Ok(true)) {
        "after automatic publication"
    } else {
        "after automatic backup attempt without publication"
    };
    match rotate() {
        Ok(report) => report_backup_rotation(&report, phase),
        Err(error) => tracing::warn!(
            phase,
            %error,
            "integrity guard: backup retention failed; automatic backup outcome is unchanged"
        ),
    }
    result
}

pub fn report_backup_rotation(report: &crate::backup_rotation::RotateReport, phase: &'static str) {
    if report.window_images_deleted > 0 {
        tracing::warn!(
            phase,
            window_images_deleted = report.window_images_deleted,
            "backup retention removed newest images because the publication budget stayed exhausted"
        );
    }
    if report.unlinks_with_unobserved_readers > 0 {
        tracing::info!(
            phase,
            unlinks_with_unobserved_readers = report.unlinks_with_unobserved_readers,
            bytes_unlinked_with_unobserved_readers = report.bytes_unlinked_with_unobserved_readers,
            "verified superseded backup paths unlinked with incomplete reader visibility; physical blocks may remain until open descriptors and mappings close"
        );
    }
    if !report.failures.is_empty()
        || report.admission_refused
        || report.inventory_incomplete
        || report.unlinks_with_unobserved_readers > 0
        || report.unconfirmed_moves > 0
        || report.unconfirmed_deletions > 0
    {
        tracing::warn!(
            phase,
            empty_directories_deleted = report.empty_directories_deleted,
            staged = report.staged,
            deleted = report.deleted,
            kept = report.kept,
            bytes_staged = report.bytes_staged,
            bytes_deleted = report.bytes_deleted,
            bytes_reclaimed = report.bytes_reclaimed,
            unlinks_with_unobserved_readers = report.unlinks_with_unobserved_readers,
            bytes_unlinked_with_unobserved_readers = report.bytes_unlinked_with_unobserved_readers,
            bytes_retained = report.bytes_retained(),
            unconfirmed_moves = report.unconfirmed_moves,
            bytes_unconfirmed_moves = report.bytes_unconfirmed_moves,
            unconfirmed_deletions = report.unconfirmed_deletions,
            bytes_unconfirmed_deletions = report.bytes_unconfirmed_deletions,
            inventory_incomplete = report.inventory_incomplete,
            admission_refused = report.admission_refused,
            work_deferred = report.work_deferred(),
            completed_pin_search_without_match = report.completed_pin_search_without_match,
            failures = report.failures.len(),
            first_failure = ?report.failures.first(),
            "backup retention completed with refusals or uncertain operations; retained bytes remain on disk"
        );
    } else if report.evicted() > 0
        || report.empty_directories_deleted > 0
        || report.deadline_reached()
        || report.work_deferred()
    {
        tracing::info!(
            phase,
            empty_directories_deleted = report.empty_directories_deleted,
            staged = report.staged,
            deleted = report.deleted,
            kept = report.kept,
            bytes_staged = report.bytes_staged,
            bytes_deleted = report.bytes_deleted,
            bytes_reclaimed = report.bytes_reclaimed,
            unlinks_with_unobserved_readers = report.unlinks_with_unobserved_readers,
            bytes_unlinked_with_unobserved_readers = report.bytes_unlinked_with_unobserved_readers,
            bytes_retained = report.bytes_retained(),
            deadline_reached = report.deadline_reached(),
            work_deferred = report.work_deferred(),
            completed_pin_search_without_match = report.completed_pin_search_without_match,
            "backup retention completed"
        );
    }
}

/// A refused exporter must not strand already superseded recovery images.
/// Reclamation has its own snapshot and filesystem proof, so it may progress
/// without admitting new staging or changing an unavailable backup journal.
#[cfg(unix)]
fn rotate_after_backup_admission_refusal(
    primary: &Path,
    retention: Option<PeriodicBackupPolicy<'_>>,
    admission: Option<&BackupParentAdmission>,
) {
    let Some(policy) = retention else {
        return;
    };
    let result = policy.rotate(primary, admission);
    match result {
        Ok(report) => report_backup_rotation(&report, "after automatic backup admission refusal"),
        Err(error) => tracing::warn!(
            %error,
            "integrity guard: automatic export remains refused; independent backup reclamation could not proceed"
        ),
    }
}

/// Acquire filesystem admission only when retry timing permits an attempt.
/// The same lease and retained-stage budget protect both producer routes. A
/// refusal goes through ordinary incomplete-attempt pacing, preserves pending
/// verified work, and is not reported as a live-database integrity failure.
fn run_admitted_backup_with<F, C>(
    primary: &Path,
    schedule: &mut AutomaticBackupSchedule,
    clock: C,
    retention: Option<PeriodicBackupPolicy<'_>>,
    produce: F,
) -> bool
where
    F: FnOnce(
        BackupKind,
        &mut dyn FnMut() -> Result<(), String>,
        Option<&BackupParentAdmission>,
    ) -> Result<bool, String>,
    C: Fn() -> Instant,
{
    #[cfg(unix)]
    if primary.as_os_str() != ":memory:" {
        let Some(requested) = schedule.next_attempt(clock()) else {
            tracing::debug!(
                retry_after_secs = schedule.retry_remaining(clock()).as_secs(),
                "integrity guard: automatic backup deferred by process-local retry pacing"
            );
            return true;
        };
        // Keep the retained-stage budget and its parent-wide lease. Only an
        // admitted exporter may acquire the mailbox journal, always in this
        // lock order, and both leases remain held through producer completion.
        let admitted = backup_budget::with_admission(primary, |admission| {
            let admission = admission.ok_or_else(|| {
                "a file-backed attempt has no retained parent admission".to_string()
            })?;
            if let Err(error) = admission.revalidate_for(primary) {
                rotate_after_backup_admission_refusal(primary, retention, Some(admission));
                return Ok(run_automatic_backup_with(schedule, &clock, |_| {
                    Err(error.to_string())
                }));
            }
            let lease = match backup_journal::AutomaticBackupLease::try_begin(
                primary, requested, admission,
            ) {
                Ok(Some(lease)) => lease,
                Ok(None) => {
                    tracing::debug!(
                        "integrity guard: automatic export deferred by durable backoff or an active exporter; health probes continue"
                    );
                    rotate_after_backup_admission_refusal(primary, retention, Some(admission));
                    return Ok(true);
                }
                Err(error) => {
                    // Journal IO is unavailable admission, not evidence that
                    // the live mailbox is corrupt. Never start an unrecorded
                    // export or weaken the existing full-verification gate.
                    tracing::warn!(
                        %error,
                        "integrity guard: automatic backup journal admission unavailable; no export started; health probes continue"
                    );
                    rotate_after_backup_admission_refusal(primary, retention, Some(admission));
                    return Ok(true);
                }
            };
            Ok(run_with_backup_lease(
                primary, schedule, &clock, retention, admission, lease, produce,
            ))
        });
        return match admitted {
            Ok(followups_allowed) => followups_allowed,
            Err(error) => {
                // Failed staging admission released its parent lease. Public
                // rotation must reacquire it before using snapshot authority;
                // its outcome cannot turn the refused exporter into success.
                rotate_after_backup_admission_refusal(primary, retention, None);
                run_automatic_backup_with(schedule, clock, |_| Err(error))
            }
        };
    }
    // Non-Unix platforms retain the existing admission path; memory-backed
    // fixtures never create a journal or a control path on disk.
    run_automatic_backup_attempt_with(schedule, clock, |kind| match backup_budget::with_admission(
        primary,
        |admission| {
            if let Some(policy) = retention
                && let Err(error) = prepare_periodic_publication(primary, policy, admission)
            {
                return if crate::backup_rotation::rotation_work_deferred(&error) {
                    Ok(AutomaticBackupAttempt::RetentionDeferred(error.to_string()))
                } else {
                    Err(error.to_string())
                };
            }
            produce(kind, &mut || Ok(()), admission).map(|published| {
                if published {
                    AutomaticBackupAttempt::Published
                } else {
                    AutomaticBackupAttempt::Skipped
                }
            })
        },
    ) {
        Ok(attempt) => attempt,
        Err(error) => AutomaticBackupAttempt::Failed(error),
    })
}

enum AutomaticBackupAttempt {
    Published,
    Skipped,
    RetentionDeferred(String),
    Failed(String),
}

impl AutomaticBackupAttempt {
    const fn completion(&self) -> BackupCompletion {
        match self {
            Self::Published => BackupCompletion::Published,
            Self::Skipped => BackupCompletion::Skipped,
            Self::RetentionDeferred(_) => BackupCompletion::RetentionDeferred,
            Self::Failed(_) => BackupCompletion::Failed,
        }
    }
}

#[cfg(unix)]
enum PeriodicPreparation {
    Ready { repair_required: bool },
    RetentionDeferred(String),
    Failed(String),
}

/// Complete one admitted attempt while its caller retains parent admission.
/// The journal, repair reservation, producer, and reclamation share one lease.
#[cfg(unix)]
fn run_with_backup_lease<F, C>(
    primary: &Path,
    schedule: &mut AutomaticBackupSchedule,
    clock: C,
    retention: Option<PeriodicBackupPolicy<'_>>,
    admission: &BackupParentAdmission,
    mut lease: backup_journal::AutomaticBackupLease,
    produce: F,
) -> bool
where
    F: FnOnce(
        BackupKind,
        &mut dyn FnMut() -> Result<(), String>,
        Option<&BackupParentAdmission>,
    ) -> Result<bool, String>,
    C: Fn() -> Instant,
{
    let preparation = match admission.revalidate_for(primary) {
        Err(error) => PeriodicPreparation::Failed(error.to_string()),
        Ok(()) => retention.map_or(
            PeriodicPreparation::Ready {
                repair_required: false,
            },
            |policy| match prepare_periodic_publication(primary, policy, Some(admission)) {
                Ok(()) => match lease.clear_retention_repair_after_admission() {
                    Ok(()) => PeriodicPreparation::Ready {
                        repair_required: false,
                    },
                    Err(error) => PeriodicPreparation::Failed(error.to_string()),
                },
                Err(error)
                    if crate::backup_rotation::periodic_reclamation_enabled()
                        && crate::backup_rotation::periodic_publication_budget_exhausted(
                            &error,
                        ) =>
                {
                    if lease.retention_repair_spent() {
                        tracing::warn!(
                            path = %primary.display(),
                            %error,
                            "automatic backups have stopped: retention cannot delete enough old backups to make room, so no new backup is taken until it can; existing backups are kept"
                        );
                    }
                    match lease.prepare_retention_repair() {
                        Ok(()) => {
                            tracing::warn!(
                                path = %primary.display(),
                                %error,
                                "automatic retention is over budget; one verified repair export may reserve the durable allowance after snapshot admission and live verification"
                            );
                            PeriodicPreparation::Ready {
                                repair_required: true,
                            }
                        }
                        Err(error) => PeriodicPreparation::Failed(error.to_string()),
                    }
                }
                Err(error) if crate::backup_rotation::rotation_work_deferred(&error) => {
                    PeriodicPreparation::RetentionDeferred(error.to_string())
                }
                Err(error) => PeriodicPreparation::Failed(error.to_string()),
            },
        ),
    };
    if lease.kind() == BackupKind::Verified {
        schedule.request_verified();
    }
    run_automatic_backup_attempt_with(schedule, &clock, |kind| {
        let attempt = match preparation {
            PeriodicPreparation::Ready { repair_required } => {
                let mut called = false;
                match produce(
                    kind,
                    &mut || {
                        if called {
                            return Err(
                                "automatic export admission was already consumed".to_string()
                            );
                        }
                        called = true;
                        admission
                            .revalidate_for(primary)
                            .map_err(|error| error.to_string())?;
                        if repair_required {
                            lease
                                .reserve_retention_repair()
                                .map_err(|error| error.to_string())?;
                        }
                        Ok(())
                    },
                    Some(admission),
                ) {
                    Ok(true) => AutomaticBackupAttempt::Published,
                    Ok(false) => AutomaticBackupAttempt::Skipped,
                    Err(error) => AutomaticBackupAttempt::Failed(error),
                }
            }
            PeriodicPreparation::RetentionDeferred(detail) => {
                AutomaticBackupAttempt::RetentionDeferred(detail)
            }
            PeriodicPreparation::Failed(error) => AutomaticBackupAttempt::Failed(error),
        };
        // Replenish the repair allowance only at the next attempt's ordinary
        // admission above. Post-producer cleanup may have completed an unlink
        // but failed its durability check: a smaller inventory does not erase
        // that receipt, and completion alone must not replenish the allowance.
        let completion = attempt.completion();
        if let Err(error) = lease.finish(completion) {
            // A torn update retains the preceding synced intent. Keep the
            // producer's actual result and its fresh-verification requirement.
            tracing::warn!(
                %error,
                "integrity guard: automatic backup completion journal update failed; subsequent admission remains conservative"
            );
        }
        attempt
    })
}

/// `Ok(true)` means an artifact was actually published, `Ok(false)` means the
/// producer skipped it. A skipped verified snapshot cannot certify the live
/// mailbox or clear failure history. Other backup failures remain best-effort
/// and are not reclassified as live corruption merely because staging failed.
fn run_automatic_backup_with<F, C>(
    schedule: &mut AutomaticBackupSchedule,
    clock: C,
    produce: F,
) -> bool
where
    F: FnOnce(BackupKind) -> Result<bool, String>,
    C: Fn() -> Instant,
{
    run_automatic_backup_attempt_with(schedule, clock, |kind| match produce(kind) {
        Ok(true) => AutomaticBackupAttempt::Published,
        Ok(false) => AutomaticBackupAttempt::Skipped,
        Err(error) => AutomaticBackupAttempt::Failed(error),
    })
}

fn run_automatic_backup_attempt_with<F, C>(
    schedule: &mut AutomaticBackupSchedule,
    clock: C,
    produce: F,
) -> bool
where
    F: FnOnce(BackupKind) -> AutomaticBackupAttempt,
    C: Fn() -> Instant,
{
    let Some(kind) = schedule.next_attempt(clock()) else {
        tracing::debug!(
            retry_after_secs = schedule.retry_remaining(clock()).as_secs(),
            consecutive_failures = schedule.consecutive_failures(),
            "integrity guard: automatic backup deferred after incomplete prior attempt; health probes continue"
        );
        return true;
    };
    let attempt = produce(kind);
    let completion = attempt.completion();
    let completed_at = clock();
    schedule.complete(kind, completion, completed_at);
    match attempt {
        AutomaticBackupAttempt::Failed(error) => tracing::warn!(
            ?kind,
            %error,
            consecutive_failures = schedule.consecutive_failures(),
            retry_after_secs = schedule.retry_remaining(completed_at).as_secs(),
            "integrity guard: automatic backup failed; preserving evidence and backing off both backup routes"
        ),
        AutomaticBackupAttempt::RetentionDeferred(detail) => tracing::info!(
            ?kind,
            %detail,
            consecutive_failures = schedule.consecutive_failures(),
            retry_after_secs = schedule.retry_remaining(completed_at).as_secs(),
            "integrity guard: automatic backup deferred while bounded retention completes; retrying on short bounded pacing"
        ),
        AutomaticBackupAttempt::Skipped if kind == BackupKind::Verified => {
            tracing::warn!(
                retry_after_secs = schedule.retry_remaining(completed_at).as_secs(),
                "integrity guard: verified snapshot was not published; retaining pending request and requiring fresh full evidence"
            );
            return false;
        }
        AutomaticBackupAttempt::Published | AutomaticBackupAttempt::Skipped => {}
    }
    true
}

fn run_archive_drift_cycle(sqlite_path: &Path, storage_root: &Path, full_completed: bool) {
    // The quick path retries only previously deferred work (#219). The full
    // path additionally discovers drift arising after bootstrap. Neither may
    // run before a required full verification has actually succeeded.
    let result = if full_completed {
        mcp_agent_mail_db::pool::reconcile_archive_drift_full_cycle(sqlite_path, storage_root)
    } else {
        mcp_agent_mail_db::pool::retry_archive_drift_reconcile(sqlite_path, storage_root)
    };
    match result {
        Ok(true) => tracing::info!(
            full_completed,
            "integrity guard: reconciled archive-ahead drift after integrity verification"
        ),
        Ok(false) => {}
        Err(error) if full_completed => tracing::warn!(
            %error,
            "integrity guard: full-cycle archive drift reconcile failed"
        ),
        Err(error) => tracing::debug!(
            %error,
            "integrity guard: archive drift reconcile attempt failed; will retry next eligible cycle"
        ),
    }
}

/// Hot tables the GH#214 cross-count guards: the tables whose acknowledged
/// writes the field reports lost (agents on both legs; messages and
/// message_recipients in the 2026-08-12 production follow-up), plus their
/// join anchors.
const CROSS_COUNT_TABLES: &[&str] = &[
    "projects",
    "agents",
    "messages",
    "message_recipients",
    "file_reservations",
];

/// Open the live family for the cross-count only after the database crate's
/// guarded read-only family and namespace admission.
fn open_index_table_cross_count_connection(
    sqlite_path: &Path,
) -> std::io::Result<mcp_agent_mail_db::GuardedReadOnlyConn> {
    crate::open_read_only_sync_db_connection_with_busy_timeout(
        sqlite_path.to_string_lossy().as_ref(),
        crate::BEST_EFFORT_SYNC_DB_BUSY_TIMEOUT_MS,
        "integrity guard index/table cross-count",
    )
}

/// Run the GH#214 index-vs-table cross-count against a read-only connection.
///
/// Returns `Ok(Some(message))` for a mismatch, `Ok(None)` after a completed
/// comparison with no mismatch, and `Err` for unavailable evidence. Probe
/// failures are not automatically corruption, but must not authorize recovery.
/// Honest scope: this catches the desync class only; a mutually
/// consistent database missing acknowledged rows (the GH#213 Windows silent
/// class) is invisible to any server-side arithmetic.
fn run_index_table_cross_count(sqlite_path: &Path) -> Result<Option<String>, String> {
    let conn = open_index_table_cross_count_connection(sqlite_path)
        .map_err(|error| format!("cross-count read-only open failed: {error}"))?;
    let result = mcp_agent_mail_db::integrity::index_table_cross_count(&conn, CROSS_COUNT_TABLES);
    // This is a true read-only observer. Its ordinary Drop path preserves the
    // live WAL/namespace family; the writable close helper may checkpoint it.
    drop(conn);
    let mismatches = result.map_err(|error| format!("cross-count probe failed: {error}"))?;
    for mismatch in &mismatches {
        tracing::error!(
            table = %mismatch.table,
            index = %mismatch.index,
            table_rows = mismatch.table_rows,
            index_rows = mismatch.index_rows,
            "integrity guard: index/table cross-count desync (GH#214)"
        );
    }
    Ok(mismatches
        .first()
        .map(mcp_agent_mail_db::integrity::CrossCountMismatch::as_corruption_message))
}

/// Whether a maintenance task with cadence `interval_secs` is due, given when
/// it last ran (`last`) relative to `now`.
///
/// `interval_secs == 0` disables the task; a task that has never run is always
/// due. Pure (no clock/IO) so the maintenance schedule is unit-testable without
/// real time (bead K4).
fn maintenance_task_due(interval_secs: u64, last: Option<Instant>, now: Instant) -> bool {
    if interval_secs == 0 {
        return false;
    }
    last.map_or(true, |last| {
        now.saturating_duration_since(last) >= Duration::from_secs(interval_secs)
    })
}

fn run_atc_age_maintenance(pool: &DbPool) {
    let started = Instant::now();
    let metrics = mcp_agent_mail_core::global_metrics();
    let result =
        mcp_agent_mail_db::atc_queries::sweep_experience_age(pool, mcp_agent_mail_db::now_micros());
    let elapsed = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    metrics.db.maintenance_duration_us.record(elapsed);
    let Ok(report) = result else {
        metrics.db.maintenance_failures_total.inc();
        metrics.atc.record_derivation_error("retention_age");
        metrics.atc.record_sweep("retention_age_failed", elapsed, 0);
        tracing::warn!("ATC age sweep failed; retrying on the next maintenance interval");
        return;
    };
    metrics
        .atc
        .record_sweep("retention_age", elapsed, report.expired);
    if report.held > 0 {
        tracing::warn!(
            held = report.held,
            "ATC age sweep retained rows without a verifiable summary"
        );
    }
    if report != mcp_agent_mail_db::atc_queries::ExperienceAgeSweep::default() {
        tracing::info!(
            expired = report.expired,
            summarized = report.summarized,
            compacted = report.compacted,
            stale_open = report.stale_open,
            more = report.more,
            "ATC age sweep committed"
        );
    }
}

/// Run one maintenance op, timing it and recording per-op metrics.
///
/// Success bumps the op's run counter, records the duration in the shared
/// maintenance-duration histogram, and stamps the op's last-run gauge. Failure
/// bumps the shared failure counter and logs — maintenance never propagates an
/// error to the worker loop or the request path.
fn run_maintenance_op<F, E>(
    op: &str,
    run: F,
    runs_total: &mcp_agent_mail_core::Counter,
    last_run_us: &mcp_agent_mail_core::GaugeU64,
) where
    F: FnOnce() -> Result<(), E>,
    E: std::fmt::Display,
{
    let db = &mcp_agent_mail_core::global_metrics().db;
    let started = Instant::now();
    match run() {
        Ok(()) => {
            let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            db.maintenance_duration_us.record(elapsed_us);
            runs_total.inc();
            let now_us =
                u64::try_from(mcp_agent_mail_core::timestamps::now_micros().max(0)).unwrap_or(0);
            last_run_us.set(now_us);
            tracing::debug!(op, elapsed_us, "db maintenance op completed");
        }
        Err(err) => {
            db.maintenance_failures_total.inc();
            tracing::warn!(op, error = %err, "db maintenance op failed; will retry next cycle");
        }
    }
}

/// Run any due background SQLite maintenance ops (bead K4): passive WAL
/// checkpoint, `ANALYZE`, and ATC-sidecar `VACUUM`, each on its own configured
/// cadence, plus re-applying the configured `journal_size_limit`. The primary
/// mailbox is compacted only by an explicit offline `am doctor vacuum --yes`.
///
/// Runs on the integrity-guard worker thread against its own connection, so it
/// never touches the request/dispatch hot path. Each op is bounded and
/// best-effort: failures are recorded and retried on the next cycle, never
/// fatal. The `last_*` cursors are advanced whenever a task is attempted so a
/// persistently-failing op still backs off to its interval instead of spinning.
fn run_db_maintenance_cycle(
    pool: &DbPool,
    config: &Config,
    sqlite_path: &Path,
    now: Instant,
    last_checkpoint: &mut Option<Instant>,
    last_analyze: &mut Option<Instant>,
    last_vacuum: &mut Option<Instant>,
    last_atc_retention: &mut Option<Instant>,
    last_doctor_retention: &mut Option<Instant>,
) {
    if !config.db_maintenance_enabled {
        return;
    }
    // #219: checkpoint/ANALYZE rewrite live-file state; hold the
    // in-process write lease so a recovery promotion cannot rename the file
    // out from under them (a VACUUM racing a promotion would rebuild the
    // quarantined generation and recreate sidecars at the live paths).
    let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
    let db = &mcp_agent_mail_core::global_metrics().db;

    // Bound WAL growth (cheap, idempotent) so a checkpoint truncates back to the
    // configured cap.
    if config.db_journal_size_limit_bytes > 0
        && let Err(err) = pool.set_journal_size_limit(config.db_journal_size_limit_bytes)
    {
        tracing::debug!(error = %err, "db maintenance: journal_size_limit apply failed");
    }

    if maintenance_task_due(config.db_checkpoint_interval_secs, *last_checkpoint, now) {
        run_maintenance_op(
            "passive_wal_checkpoint",
            || pool.wal_checkpoint_passive().map(|_frames| ()),
            &db.maintenance_checkpoint_runs_total,
            &db.maintenance_last_checkpoint_us,
        );
        *last_checkpoint = Some(now);
    }

    if maintenance_task_due(config.db_analyze_interval_secs, *last_analyze, now) {
        run_maintenance_op(
            "analyze",
            || pool.analyze(),
            &db.maintenance_analyze_runs_total,
            &db.maintenance_last_analyze_us,
        );
        *last_analyze = Some(now);
    }

    if maintenance_task_due(config.db_vacuum_interval_secs, *last_vacuum, now) {
        // GH#372: never rebuild the primary mailbox under a running server.
        // An engine upgrade fixes future insertions, but existing sparse index
        // pages require explicit, backed-up offline compaction. A scheduled
        // rewrite must not bypass the doctor's exclusive activity locks.
        // br-fv0s1: retain compaction for the isolated ATC telemetry sidecar;
        // it contains no mailbox messages. No-op if it was never created.
        run_maintenance_op(
            "vacuum_atc_sidecar",
            || pool.vacuum_atc_sidecar(),
            &db.maintenance_vacuum_runs_total,
            &db.maintenance_last_vacuum_us,
        );
        *last_vacuum = Some(now);
    }

    // Age applies even below the cap or with the count limit disabled.
    // Separate transactions ensure a failed age pass cannot disable the
    // emergency ceiling (or vice versa).
    if maintenance_task_due(
        config.atc_retention_sweep_interval_secs,
        *last_atc_retention,
        now,
    ) {
        run_atc_age_maintenance(pool);
        let started = Instant::now();
        match mcp_agent_mail_db::atc_queries::enforce_experience_row_ceiling(
            pool,
            config.atc_experience_max_rows,
        ) {
            Ok(evicted) => {
                let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                db.maintenance_duration_us.record(elapsed_us);
                if evicted > 0 {
                    tracing::info!(
                        evicted,
                        max_rows = config.atc_experience_max_rows,
                        elapsed_us,
                        "ATC experience ceiling evicted rows"
                    );
                }
            }
            Err(err) => {
                db.maintenance_failures_total.inc();
                tracing::warn!(
                    error = %err,
                    "atc experience-ceiling sweep failed; will retry next cycle"
                );
            }
        }
        *last_atc_retention = Some(now);
    }

    // br-mudrv / br-kp1in.36: OBSERVE + ALERT only. Evidence already staged
    // for reclaim, direct backups and retained proactive exports still occupy
    // disk even when the reclaim planner would move nothing. Use the same
    // full footprint and alarm policy as the native health surfaces. This
    // never authorizes deletion, reclamation, or bypassing backup admission.
    if config.doctor_retention_enabled
        && maintenance_task_due(
            config.doctor_retention_sweep_interval_secs,
            *last_doctor_retention,
            now,
        )
    {
        let now_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_micros()).ok())
            .unwrap_or(0);
        let live_database_bytes = std::fs::metadata(sqlite_path).map_or(0, |meta| meta.len());
        let policy = mcp_agent_mail_db::recovery_retention::RetentionPolicy {
            keep_min: usize::try_from(config.doctor_retention_keep_min).unwrap_or(usize::MAX),
            max_age_secs: config.doctor_retention_max_age_secs,
            max_total_bytes_per_category:
                mcp_agent_mail_db::recovery_retention::effective_byte_budget_per_category(
                    config.doctor_retention_max_bytes_per_category,
                    live_database_bytes,
                ),
        };
        match mcp_agent_mail_db::recovery_retention::retention_resident_stats(
            &config.storage_root,
            sqlite_path,
            Some((policy, now_us)),
        ) {
            Ok(stats) => {
                let resident_attention =
                    stats.resident_attention(config.doctor_retention_alert_bytes);
                let reclaimable_attention =
                    stats.reclaimable_attention(config.doctor_retention_alert_bytes);
                if resident_attention || reclaimable_attention {
                    tracing::warn!(
                        resident_bytes = stats.resident_bytes,
                        live_database_bytes = ?stats.live_database_bytes,
                        resident_bytes_by_category = ?stats.resident_bytes_by_category,
                        reclaimable_bytes = stats.reclaimable_bytes,
                        reclaimable_staging_bytes = stats.reclaimable_staging_bytes,
                        resident_attention,
                        reclaimable_attention,
                        alert_bytes = config.doctor_retention_alert_bytes,
                        "retained recovery evidence exceeds its health threshold; inspect `am doctor health` and `am doctor reclaim --dry-run`; consolidation preserves evidence and does not free disk (br-kp1in.36)"
                    );
                } else if stats.reclaimable_bytes > 0 {
                    tracing::debug!(
                        resident_bytes = stats.resident_bytes,
                        reclaimable_bytes = stats.reclaimable_bytes,
                        "doctor recovery debris reclaimable but under alert threshold"
                    );
                }
            }
            Err(error) => tracing::warn!(
                %error,
                path = %sqlite_path.display(),
                "retention footprint unavailable; no empty or healthy inventory inferred; evidence preserved (br-kp1in.36)"
            ),
        }
        *last_doctor_retention = Some(now);
    }
}

#[cfg(test)]
fn handle_integrity_error(
    phase: &str,
    error_message: &str,
    sqlite_path: &Path,
    storage_root: &Path,
    last_recovery_attempt: &mut Option<Instant>,
) {
    // Test compatibility shim: exercises one observation with a fresh log.
    let mut standing_defects = StandingDefectLog::default();
    handle_integrity_error_with_log(
        phase,
        error_message,
        sqlite_path,
        storage_root,
        last_recovery_attempt,
        &mut standing_defects,
    );
}

fn handle_integrity_error_with_log(
    phase: &str,
    error_message: &str,
    sqlite_path: &Path,
    storage_root: &Path,
    last_recovery_attempt: &mut Option<Instant>,
    standing_defects: &mut StandingDefectLog,
) {
    let recoverable = is_sqlite_recovery_error_message(error_message)
        || is_corruption_error_message(error_message);
    if !recoverable {
        tracing::warn!(
            phase,
            error = %error_message,
            "integrity guard: non-recoverable integrity error"
        );
        return;
    }

    let now = Instant::now();
    if let Some(last) = *last_recovery_attempt
        && now.duration_since(last) < Duration::from_secs(RECOVERY_MIN_INTERVAL_SECS)
    {
        tracing::warn!(
            phase,
            error = %error_message,
            "integrity guard: recovery throttled after recent attempt"
        );
        return;
    }
    *last_recovery_attempt = Some(now);

    let storage_root_present = storage_root.is_dir();
    // GH#288: honest recovery wording — when the durable recovery breaker
    // beside the DB records that reconstruct fails deterministically, do not
    // promise a reconstruct that will never run.
    let recovery_note = recovery_availability_note(sqlite_path);
    // GH#288: fingerprint + backoff. An unchanged standing defect logs the
    // TRANSITION at WARN once, a "still standing" reminder at WARN on a
    // 6-hourly cadence, and every other observation at debug — so a journal
    // monitor sees state changes, not ~23 identical WARN pairs per day.
    match standing_defects.observe(phase, error_message) {
        Some(verdict) if verdict.new_detection => {
            // #105 flagged this line as confusing — "recovery is disabled"
            // reads as "nothing will happen" but in fact the query path
            // triggers `reconstruct_sqlite_file_with_archive_salvage` on its
            // own when a tool reads against a broken verdict (see
            // `mcp-agent-mail-tools::tool_util::live_db_is_suspect`). What
            // this branch actually does is *surface* the detection and leave
            // the mutation to the query path's admission-controlled
            // reconstruct, so say that plainly.
            tracing::warn!(
                phase,
                path = %sqlite_path.display(),
                error = %error_message,
                storage_root_present,
                recovery = %recovery_note,
                "integrity guard detected recoverable sqlite corruption; background guard does not mutate the live db"
            );
        }
        Some(verdict) => {
            tracing::warn!(
                phase,
                path = %sqlite_path.display(),
                error = %error_message,
                storage_root_present,
                recovery = %recovery_note,
                first_seen_unix = verdict.first_seen_unix,
                observations = verdict.observations,
                "integrity guard: standing sqlite defect unchanged since first detection"
            );
        }
        None => {
            tracing::debug!(
                phase,
                path = %sqlite_path.display(),
                "integrity guard: standing sqlite defect re-observed (unchanged; suppressed repeat warn)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lower-case hex of a digest: sha2 0.11 output does not implement
    /// `LowerHex`.
    #[cfg(target_os = "linux")]
    fn lower_hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        bytes
            .iter()
            .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    }

    fn exercise_startup_skip(maintenance: bool) {
        // The actual worker, integrity evidence and maintenance counters are
        // process-global. Run this exact regression in its own libtest child.
        const CHILD: &str = "AM_TEST_INTEGRITY_PERIODIC_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named libtest thread");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, name)
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated {name} failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        mcp_agent_mail_core::config::with_isolated_default_storage_root_and_env_overrides_for_test(
            &[
                ("DATABASE_URL", ""),
                ("INTEGRITY_CHECK_ON_STARTUP", "false"),
                ("INTEGRITY_GUARD_ENABLED", "true"),
                ("INTEGRITY_QUICK_CHECK_INTERVAL_SECONDS", "1"),
                ("INTEGRITY_CHECK_INTERVAL_HOURS", "1"),
                (
                    "DB_MAINTENANCE_ENABLED",
                    if maintenance { "true" } else { "false" },
                ),
                ("DB_CHECKPOINT_INTERVAL_SECS", "1"),
                ("DB_ANALYZE_INTERVAL_SECS", "0"),
                ("DB_VACUUM_INTERVAL_SECS", "0"),
            ],
            |root| {
                std::fs::create_dir_all(root).unwrap();
                let mut config = Config::from_env();
                let path = root.join("periodic.sqlite3");
                config.database_url = mcp_agent_mail_core::disk::sqlite_url_from_path(&path);
                let conn =
                    mcp_agent_mail_db::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
                conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                    .unwrap();
                conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
                    .unwrap();
                drop(conn);
                assert_eq!(
                    mcp_agent_mail_db::integrity::integrity_metrics().checks_total,
                    0
                );
                let started_us = mcp_agent_mail_db::now_micros();
                start(&config);
                struct StopWorker;
                impl Drop for StopWorker {
                    fn drop(&mut self) {
                        shutdown();
                    }
                }
                let stop = StopWorker;
                let db = &mcp_agent_mail_core::global_metrics().db;
                let deadline = Instant::now() + Duration::from_secs(30);
                while db.integrity_guard_first_check_due_us.load() == 0 && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let first_due = db.integrity_guard_first_check_due_us.load();
                assert!(first_due >= u64::try_from(started_us).unwrap() + 1_000_000);
                let snapshot = mcp_agent_mail_db::snapshot::snapshot_meta_path(&path);
                loop {
                    let evidence = mcp_agent_mail_db::integrity::integrity_metrics();
                    if evidence.last_full_check_outcome
                        == mcp_agent_mail_db::IntegrityCheckOutcome::Passed
                        && snapshot.is_file()
                        && (!maintenance || db.maintenance_checkpoint_runs_total.load() > 0)
                    {
                        assert!(evidence.last_full_check_ts >= i64::try_from(first_due).unwrap());
                        assert_eq!(evidence.failures_since_last_ok, 0);
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "periodic worker did not finish: {evidence:?}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                drop(stop);
                assert_eq!(db.integrity_guard_first_check_due_us.load(), 0);
                assert_eq!(db.maintenance_checkpoint_runs_total.load() > 0, maintenance);
                assert_eq!(db.maintenance_analyze_runs_total.load(), 0);
                assert_eq!(db.maintenance_vacuum_runs_total.load(), 0);
            },
        );
    }

    #[test]
    fn skipped_startup_still_runs_real_periodic_checks_backups_and_maintenance() {
        exercise_startup_skip(true);
    }

    #[test]
    fn disabled_maintenance_preserves_real_periodic_checks_and_backups() {
        exercise_startup_skip(false);
    }

    #[test]
    fn guard_enablement_is_independent_of_startup_and_maintenance() {
        let mut config = Config {
            database_url: "sqlite:///explicit-mailbox.sqlite3".to_string(),
            integrity_check_on_startup: false,
            db_maintenance_enabled: false,
            ..Config::default()
        };
        assert!(enabled_for(&config));
        config.integrity_guard_enabled = false;
        assert!(!enabled_for(&config));
        config.integrity_check_on_startup = true;
        assert!(!enabled_for(&config));
        config.integrity_guard_enabled = true;
        config.database_url = "sqlite:///:memory:".to_string();
        assert!(!enabled_for(&config));
    }

    fn hard_live_integrity_error() -> mcp_agent_mail_db::DbError {
        mcp_agent_mail_db::DbError::IntegrityCorruption {
            message: "live integrity probe rejected the mailbox".to_string(),
            details: vec!["row 1 missing from index idx_agents_name".to_string()],
        }
    }

    #[test]
    fn live_integrity_failure_publishes_typed_write_refusal_before_reporting() {
        let breaker = mcp_agent_mail_db::CorruptionCircuitBreaker::default();
        let original = hard_live_integrity_error();
        assert!(original.classification().blocks_edits);
        let expected = original.to_string();
        let error = observe_live_integrity_result::<()>(Err(original), &breaker).unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert!(matches!(
            error,
            mcp_agent_mail_db::DbError::IntegrityCorruption { .. }
        ));
        assert!(breaker.is_tripped());
        assert_eq!(breaker.trip_count(), 1);
        assert!(breaker.refusal_error().is_some());
    }

    #[test]
    fn live_integrity_deferrals_do_not_trip_the_corruption_breaker() {
        use mcp_agent_mail_db::DbError;
        let breaker = mcp_agent_mail_db::CorruptionCircuitBreaker::default();
        for error in [
            DbError::ResourceBusy("database is locked".to_string()),
            DbError::Pool("pool exhausted".to_string()),
            DbError::Sqlite("integrity reconcile deferred: the canonical second-opinion probe could not run (database busy, locked or unavailable); the primary verdict is unconfirmed and will be re-probed on the next integrity cycle".to_string()),
            DbError::Sqlite("integrity reconcile deferred: canonical SQLite ran on a staged copy of the live database and also rejected that copy, but a copy taken while a writer is active can be torn, so its rejection is not authoritative; the primary verdict is unconfirmed and will be re-probed on the next integrity cycle".to_string()),
        ] {
            let expected = error.to_string();
            assert_eq!(
                observe_live_integrity_result::<()>(Err(error), &breaker)
                    .unwrap_err()
                    .to_string(),
                expected
            );
            assert!(!breaker.is_tripped());
            assert!(breaker.refusal_error().is_none());
        }
        assert_eq!(breaker.trip_count(), 0);
    }

    #[test]
    fn accepted_live_probe_neither_trips_nor_clears_existing_refusal() {
        let breaker = mcp_agent_mail_db::CorruptionCircuitBreaker::default();
        let accepted = || mcp_agent_mail_db::IntegrityCheckResult {
            ok: true,
            details: vec!["ok (canonical fallback)".to_string()],
            duration_us: 7,
            kind: mcp_agent_mail_db::CheckKind::Full,
        };
        let result = observe_live_integrity_result(Ok(accepted()), &breaker).unwrap();
        assert_eq!(result.details, ["ok (canonical fallback)"]);
        assert_eq!(result.duration_us, 7);
        assert!(!breaker.is_tripped());
        observe_live_integrity_result::<()>(Err(hard_live_integrity_error()), &breaker)
            .unwrap_err();
        let recovery = breaker.begin_recovery_check();
        assert!(
            observe_live_integrity_result(Ok(accepted()), &breaker)
                .unwrap()
                .ok
        );
        assert!(
            breaker.is_tripped(),
            "the remaining full-cycle checks still own recovery"
        );
        assert_eq!(breaker.trip_count(), 1);
        assert!(recovery.reset_if_unchanged());
        assert!(!breaker.is_tripped());
    }

    #[test]
    fn repeated_live_failure_invalidates_recovery_even_when_repeat_logs_are_suppressed() {
        let breaker = mcp_agent_mail_db::CorruptionCircuitBreaker::default();
        let mut log = StandingDefectLog::default();
        let first = observe_live_integrity_result::<()>(Err(hard_live_integrity_error()), &breaker)
            .unwrap_err();
        assert!(log.observe("integrity_check", &first.to_string()).is_some());
        let recovery = breaker.begin_recovery_check();
        let repeated =
            observe_live_integrity_result::<()>(Err(hard_live_integrity_error()), &breaker)
                .unwrap_err();
        assert!(
            log.observe("integrity_check", &repeated.to_string())
                .is_none()
        );
        assert_eq!(breaker.trip_count(), 2);
        assert!(!recovery.reset_if_unchanged());
        assert!(breaker.refusal_error().is_some());
    }

    #[test]
    fn real_canonical_index_finding_reaches_write_breaker_without_mutating_rows() {
        use mcp_agent_mail_db::integrity::{CheckKind, details_indicate_ok, extract_check_details};
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_memory().unwrap();
        conn.execute_raw(
            "CREATE TABLE live_probe_rows (id INTEGER PRIMARY KEY, body TEXT); \
             INSERT INTO live_probe_rows(body) VALUES ('Zebra'), ('apple'); \
             CREATE INDEX idx_live_probe ON live_probe_rows(body); \
             PRAGMA writable_schema=ON; \
             UPDATE sqlite_master SET sql= \
                 'CREATE INDEX idx_live_probe ON live_probe_rows(body COLLATE NOCASE)' \
                 WHERE name='idx_live_probe'; \
             PRAGMA writable_schema=OFF; PRAGMA schema_version=100;",
        )
        .unwrap();
        let quick = conn.query_sync("PRAGMA quick_check", &[]).unwrap();
        assert!(details_indicate_ok(&extract_check_details(
            &quick,
            CheckKind::Quick
        )));
        let rows = conn.query_sync("PRAGMA integrity_check", &[]).unwrap();
        let details = extract_check_details(&rows, CheckKind::Full);
        assert!(!details_indicate_ok(&details));
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("idx_live_probe"))
        );
        let breaker = mcp_agent_mail_db::CorruptionCircuitBreaker::default();
        let finding = mcp_agent_mail_db::DbError::IntegrityCorruption {
            message: "live integrity probe rejected the mailbox".to_string(),
            details,
        };
        observe_live_integrity_result::<()>(Err(finding), &breaker).unwrap_err();
        assert!(breaker.refusal_error().is_some());
        // The observer only publishes refusal. Reads remain possible and it
        // does not REINDEX, reconstruct, or write to the reported database.
        let remaining = conn
            .query_sync(
                "SELECT body FROM live_probe_rows NOT INDEXED ORDER BY id",
                &[],
            )
            .unwrap();
        assert_eq!(remaining[0].get_named::<String>("body").unwrap(), "Zebra");
        assert_eq!(remaining[1].get_named::<String>("body").unwrap(), "apple");
        assert!(!details_indicate_ok(&extract_check_details(
            &conn.query_sync("PRAGMA integrity_check", &[]).unwrap(),
            CheckKind::Full,
        )));
    }

    #[test]
    fn real_probe_execution_error_is_not_reclassified_as_live_corruption() {
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_memory().unwrap();
        conn.execute_raw("CREATE TABLE intact (id INTEGER PRIMARY KEY)")
            .unwrap();
        let error = conn
            .query_sync("SELECT unavailable_column FROM intact", &[])
            .unwrap_err();
        let breaker = mcp_agent_mail_db::CorruptionCircuitBreaker::default();
        let error = mcp_agent_mail_db::DbError::Sqlite(error.to_string());
        let expected = error.to_string();
        assert_eq!(
            observe_live_integrity_result::<()>(Err(error), &breaker)
                .unwrap_err()
                .to_string(),
            expected
        );
        assert!(!breaker.is_tripped());
        assert!(breaker.refusal_error().is_none());
        conn.execute_raw("INSERT INTO intact VALUES (1)").unwrap();
        let rows = conn
            .query_sync("SELECT count(*) AS n FROM intact", &[])
            .unwrap();
        assert_eq!(rows[0].get_named::<i64>("n").unwrap(), 1);
    }

    #[test]
    fn retained_staging_refuses_both_routes_without_discarding_verified_requests() {
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("mail.sqlite3");
        let backup = root.join("mail.sqlite3.bak");
        std::fs::write(&primary, b"live mailbox").unwrap();
        std::fs::write(&backup, b"verified backup").unwrap();
        for ordinal in 0..3 {
            let stage = root.join(format!(".mcp-agent-mail-proactive-backup-{ordinal:06}"));
            std::fs::create_dir(&stage).unwrap();
            std::fs::write(stage.join("snapshot.sqlite3"), b"retained evidence").unwrap();
        }
        let now = Instant::now();
        for verified in [false, true] {
            let mut schedule = AutomaticBackupSchedule::default();
            if verified {
                schedule.request_verified();
            }
            assert!(run_admitted_backup_with(
                &primary,
                &mut schedule,
                || now,
                None,
                |_, _, _| panic!("a saturated staging budget must block either producer"),
            ));
            assert_eq!(schedule.consecutive_failures(), 1);
            assert_eq!(schedule.next_attempt(now), None);
            assert_eq!(
                schedule.next_attempt(now + Duration::from_secs(900)),
                Some(if verified {
                    BackupKind::Verified
                } else {
                    BackupKind::Proactive
                }),
                "admission refusal must preserve pending verified work"
            );
        }
        assert_eq!(std::fs::read(primary).unwrap(), b"live mailbox");
        assert_eq!(std::fs::read(backup).unwrap(), b"verified backup");
        for ordinal in 0..3 {
            let stage = root.join(format!(".mcp-agent-mail-proactive-backup-{ordinal:06}"));
            assert_eq!(
                std::fs::read(stage.join("snapshot.sqlite3")).unwrap(),
                b"retained evidence"
            );
        }
    }

    #[test]
    fn backup_retry_delay_skips_filesystem_admission_too() {
        let root = tempfile::tempdir().unwrap().keep();
        let absent = root.join("absent.sqlite3");
        let now = Instant::now();
        let mut schedule = AutomaticBackupSchedule::default();
        schedule.complete(BackupKind::Proactive, BackupCompletion::Failed, now);
        assert!(run_admitted_backup_with(
            &absent,
            &mut schedule,
            || now + Duration::from_secs(1),
            None,
            |_, _, _| panic!("a paced operation must not enter admission or its producer"),
        ));
        assert_eq!(schedule.consecutive_failures(), 1);
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);
    }

    #[test]
    fn admitted_dispatch_holds_the_parent_lease_until_the_producer_returns() {
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("mail.sqlite3");
        std::fs::write(&primary, b"live mailbox").unwrap();
        let now = Instant::now();
        let mut schedule = AutomaticBackupSchedule::default();
        schedule.request_verified();
        assert!(run_admitted_backup_with(
            &primary,
            &mut schedule,
            || now,
            None,
            |kind, _before_export, admission| {
                assert_eq!(kind, BackupKind::Verified);
                admission.unwrap().revalidate_for(&primary).unwrap();
                assert!(backup_budget::with_admission(&primary, |_| Ok(())).is_err());
                rotate_after_backup_attempt_with(Ok(true), || {
                    assert!(backup_budget::with_admission(&primary, |_| Ok(())).is_err());
                    Ok(crate::backup_rotation::RotateReport::default())
                })
            },
        ));
        assert!(backup_budget::with_admission(&primary, |_| Ok(())).is_ok());
        assert_eq!(schedule.next_attempt(now), Some(BackupKind::Proactive));
    }

    /// The default policy, but with time to finish a whole pass. Every deletion
    /// looks for readers in all processes, so how far a pass gets in its usual
    /// second depends on the machine.
    #[cfg(unix)]
    const fn unhurried(root: &Path) -> PeriodicBackupPolicy<'_> {
        PeriodicBackupPolicy {
            storage_root: root,
            keep: 3,
            rotation_budget: Duration::from_secs(3600),
        }
    }

    #[cfg(unix)]
    fn isolated_default_retention_child() -> bool {
        const CHILD: &str = "AM_TEST_DEFAULT_RETENTION_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named libtest thread");
        if std::env::var(CHILD).as_deref() == Ok(name) {
            // Only this dedicated --exact child changes its process mask.
            // Reader-safe reclamation requires private fixture files and
            // directories even when the invoking worker uses umask 002.
            nix::sys::stat::umask(nix::sys::stat::Mode::S_IRWXG | nix::sys::stat::Mode::S_IRWXO);
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name)
            .env_remove("AM_BACKUP_ROTATION_DELETE")
            .env_remove("AM_BACKUP_KEEP_COUNT")
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "isolated {name} failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        false
    }

    /// Linux hides `/proc/<pid>/fd` of the owner's nondumpable processes, for
    /// example every `sshd-session` of an SSH login. The reclamation reader
    /// proof cannot inspect them and refuses every deletion, so a drain can be
    /// asserted only where the owner's whole process table is observable.
    #[cfg(unix)]
    fn owner_processes_fully_observable() -> bool {
        #[cfg(target_os = "linux")]
        {
            let uids = |process: &Path| -> Vec<u32> {
                std::fs::read_to_string(process.join("status"))
                    .ok()
                    .and_then(|status| {
                        status.lines().find_map(|line| {
                            line.strip_prefix("Uid:").map(|uids| {
                                uids.split_whitespace()
                                    .filter_map(|uid| uid.parse().ok())
                                    .collect()
                            })
                        })
                    })
                    .unwrap_or_default()
            };
            let owner = uids(Path::new("/proc/self"))[1];
            std::fs::read_dir("/proc")
                .unwrap()
                .flatten()
                .all(|process| {
                    let pid = process.file_name();
                    if pid.to_str().is_none_or(|pid| pid.parse::<u32>().is_err())
                        || !uids(&process.path()).contains(&owner)
                    {
                        return true;
                    }
                    match std::fs::read_dir(process.path().join("fd")) {
                        Ok(_) => true,
                        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
                    }
                })
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }

    #[cfg(unix)]
    fn retention_mailbox(root: &Path) -> (PathBuf, DbPool) {
        let primary = root.join("mail.sqlite3");
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(primary.to_str().unwrap())
            .expect("create real canonical mailbox");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("initialize real mailbox schema");
        conn.execute_raw(
            "INSERT INTO db_identity(singleton, generation_id) \
             VALUES (0, '35935935935935935935935935935935')",
        )
        .expect("seed the mailbox lineage before any snapshot is copied");
        conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
            .unwrap();
        drop(conn);
        let pool = mcp_agent_mail_db::create_pool(&DbPoolConfig {
            database_url: format!("sqlite:///{}", primary.display()),
            storage_root: Some(root.to_path_buf()),
            ..DbPoolConfig::default()
        })
        .expect("create real backup pool");
        (primary, pool)
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn refused_periodic_inventory_drains_empty_batches_without_export() {
        use mcp_agent_mail_db::snapshot::{
            SnapshotRetentionGuard, record_snapshot_metadata, snapshot_bak_path, snapshot_meta_path,
        };

        const EMPTY_BATCHES: usize = 16_641;
        const MAX_REMOVED_PER_PASS: usize = 128;

        if !isolated_default_retention_child() {
            return;
        }
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let (primary, _pool) = retention_mailbox(&root);
        let live = std::fs::read(&primary).unwrap();
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        record_snapshot_metadata(&primary, 2_000_000_000_000_000).unwrap();
        let metadata = std::fs::read(snapshot_meta_path(&primary)).unwrap();
        let reclaimable = root.join("doctor/reclaimable");
        std::fs::create_dir_all(&reclaimable).unwrap();
        let unknown = reclaimable.join("operator-empty-evidence");
        let recorded = reclaimable.join("rotation-20000101T000000Z");
        let nested = reclaimable.join("rotation-20000101T000000Z-1");
        std::fs::create_dir(&unknown).unwrap();
        std::fs::create_dir(&recorded).unwrap();
        std::fs::write(
            recorded.join("manifest.json"),
            b"recovery transaction evidence",
        )
        .unwrap();
        std::fs::create_dir_all(nested.join("unfinished-stage")).unwrap();

        // Use the original oversized backlog, not a reduced inventory limit.
        // Even the maximum one-pass drain leaves publication inventory incomplete.
        for index in 0..EMPTY_BATCHES {
            std::fs::create_dir(
                reclaimable.join(format!("rotation-20000101T000000Z-{}", index + 10)),
            )
            .unwrap();
        }
        let remaining = || {
            std::fs::read_dir(&reclaimable)
                .unwrap()
                .map(Result::unwrap)
                .count()
                - 3
        };
        let policy = PeriodicBackupPolicy::new(&root, 3);
        let refusal = crate::backup_rotation::admit_periodic_publication(&root, &primary, 3)
            .expect_err("the original backlog exceeds the inventory bound");
        assert!(!crate::backup_rotation::periodic_publication_budget_exhausted(&refusal));
        assert_eq!(remaining(), EMPTY_BATCHES);

        // Independent cleanup still needs both an unspent work quantum and
        // snapshot admission. Neither refusal may turn into a repair export.
        for (budget, hold_authority) in [
            (Duration::ZERO, false),
            (crate::backup_rotation::BACKGROUND_ROTATION_BUDGET, true),
        ] {
            let _reader =
                hold_authority.then(|| SnapshotRetentionGuard::acquire(&primary).unwrap());
            let refused = prepare_periodic_publication(
                &primary,
                PeriodicBackupPolicy {
                    rotation_budget: budget,
                    ..policy
                },
                None,
            )
            .unwrap_err();
            assert_eq!(refused.to_string(), refusal.to_string());
            assert_eq!(remaining(), EMPTY_BATCHES);
        }

        let now = Instant::now();
        let mut schedule = AutomaticBackupSchedule::default();
        schedule.request_verified();
        assert!(run_admitted_backup_with(
            &primary,
            &mut schedule,
            || now,
            Some(policy),
            |_, _, _| panic!("incomplete inventory cannot admit a producer or repair export"),
        ));
        let retained = remaining();
        assert!(
            (EMPTY_BATCHES - MAX_REMOVED_PER_PASS..EMPTY_BATCHES).contains(&retained),
            "a refused automatic attempt must drain one bounded pass: {retained}"
        );
        assert_eq!(schedule.consecutive_failures(), 1);
        assert_eq!(
            schedule.retry_remaining(now),
            schedule::BACKUP_RETRY_INITIAL
        );
        assert_eq!(schedule.next_attempt(now), None);
        assert_eq!(
            schedule.next_attempt(now + schedule::BACKUP_RETRY_INITIAL),
            Some(BackupKind::Verified)
        );
        assert_eq!(next_rotation_continuation(&primary), None);
        let refused = crate::backup_rotation::admit_periodic_publication(&root, &primary, 3)
            .expect_err("one bounded pass cannot complete the oversized inventory");
        assert!(!crate::backup_rotation::periodic_publication_budget_exhausted(&refused));

        let retry_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 24 * 3600;
        backup_budget::with_admission(&primary, |_| {
            let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                &primary,
                BackupKind::Verified,
                retry_at,
            )
            .unwrap()
            .unwrap();
            assert!(!lease.retention_repair_spent());
            lease.finish(BackupCompletion::Skipped).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&primary).unwrap(), live);
        assert_eq!(std::fs::read(&backup).unwrap(), live);
        assert_eq!(
            std::fs::read(snapshot_meta_path(&primary)).unwrap(),
            metadata
        );
        assert_eq!(
            std::fs::read(recorded.join("manifest.json")).unwrap(),
            b"recovery transaction evidence"
        );
        assert!(unknown.is_dir());
        assert!(nested.join("unfinished-stage").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn bounded_rotation_continuations_rest_respect_gates_and_never_publish() {
        use mcp_agent_mail_db::snapshot::{
            SnapshotRetentionGuard, record_snapshot_metadata, snapshot_bak_path, snapshot_meta_path,
        };

        if !isolated_default_retention_child() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (primary, _pool) = retention_mailbox(&root);
        let live = std::fs::read(&primary).unwrap();
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        record_snapshot_metadata(&primary, 2_000_000_000_000_000).unwrap();
        let metadata = std::fs::read(snapshot_meta_path(&primary)).unwrap();
        for day in 1..=6 {
            std::fs::copy(
                &primary,
                root.join(format!("mail.sqlite3.bak.200001{day:02}_000000")),
            )
            .unwrap();
        }
        let wall_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        backup_journal::AutomaticBackupLease::try_begin_at(
            &primary,
            BackupKind::Proactive,
            wall_now,
        )
        .unwrap()
        .unwrap()
        .finish(BackupCompletion::Skipped)
        .unwrap();
        let journal = root.join("mail.sqlite3.automatic-backup-state");
        let journal_before = std::fs::read(&journal).unwrap();
        let policy = PeriodicBackupPolicy {
            rotation_budget: Duration::from_secs(3600),
            ..PeriodicBackupPolicy::new(&root, 3)
        };
        let expired = PeriodicBackupPolicy {
            rotation_budget: Duration::ZERO,
            ..policy
        };
        let error = prepare_periodic_publication(&primary, expired, None)
            .expect_err("a spent cleanup quantum cannot permit publication");
        assert!(
            error
                .get_ref()
                .is_some_and(|error| error.is::<crate::backup_rotation::RotationWorkDeferred>())
        );
        assert!(!crate::backup_rotation::periodic_publication_budget_exhausted(&error));
        let deferred = expired.rotate(&primary, None);
        assert!(deferred.as_ref().unwrap().work_deferred());
        assert_eq!(deferred.as_ref().unwrap().evicted(), 0);
        let completed = Instant::now();
        record_rotation_continuation(&primary, &deferred, Duration::from_secs(2), completed);
        let due = completed + Duration::from_secs(18);
        assert_eq!(next_rotation_continuation(&primary), Some(due));

        let callbacks = std::cell::Cell::new(0);
        for (at, allowed, shutdown) in [
            (
                due.checked_sub(Duration::from_nanos(1))
                    .expect("continuation due time permits a one-nanosecond lookback"),
                true,
                false,
            ),
            (due, false, false),
            (due, true, true),
        ] {
            assert!(!run_rotation_continuation_if_due(
                &primary,
                at,
                allowed,
                shutdown,
                || {
                    callbacks.set(callbacks.get() + 1);
                    policy.rotate(&primary, None)
                },
            ));
        }
        assert_eq!(callbacks.get(), 0);
        assert_eq!(next_rotation_continuation(&primary), Some(due));
        assert!(run_rotation_continuation_if_due(
            &primary,
            due,
            true,
            false,
            || {
                callbacks.set(callbacks.get() + 1);
                let report = policy.rotate(&primary, None)?;
                assert_eq!(report.deleted, 4, "{report:?}");
                assert!(!report.work_deferred(), "{report:?}");
                Ok(report)
            },
        ));
        assert_eq!(callbacks.get(), 1);
        assert_eq!(next_rotation_continuation(&primary), None);

        // A new backlog can schedule another slice, but a real busy authority
        // is a refusal: it ends fast continuation instead of spinning.
        for day in 7..=9 {
            std::fs::copy(
                &primary,
                root.join(format!("mail.sqlite3.bak.200001{day:02}_000000")),
            )
            .unwrap();
        }
        let deferred = expired.rotate(&primary, None);
        let completed = due + Duration::from_secs(1);
        record_rotation_continuation(&primary, &deferred, Duration::from_millis(10), completed);
        let due = completed + Duration::from_secs(5);
        assert_eq!(next_rotation_continuation(&primary), Some(due));
        let _held_authority = SnapshotRetentionGuard::acquire(&primary).unwrap();
        assert!(run_rotation_continuation_if_due(
            &primary,
            due,
            true,
            false,
            || {
                callbacks.set(callbacks.get() + 1);
                let report = policy.rotate(&primary, None)?;
                assert!(report.admission_refused, "{report:?}");
                assert_eq!(report.evicted(), 0, "{report:?}");
                Ok(report)
            },
        ));
        assert_eq!(callbacks.get(), 2);
        assert_eq!(next_rotation_continuation(&primary), None);
        assert_eq!(std::fs::read(&primary).unwrap(), live);
        assert_eq!(std::fs::read(&backup).unwrap(), live);
        assert_eq!(
            std::fs::read(snapshot_meta_path(&primary)).unwrap(),
            metadata
        );
        assert_eq!(std::fs::read(&journal).unwrap(), journal_before);
    }

    #[cfg(unix)]
    #[test]
    fn deferred_pin_search_preserves_repair_allowance_until_a_complete_sweep() {
        use mcp_agent_mail_db::snapshot::{
            record_snapshot_metadata, snapshot_bak_path, snapshot_meta_path,
            verified_snapshot_source_path,
        };

        if !isolated_default_retention_child() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (primary, pool) = retention_mailbox(&root);
        let live = std::fs::read(&primary).unwrap();
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let mut metadata = record_snapshot_metadata(&primary, 1_700_000_000_000_000).unwrap();
        metadata.snapshot_sha256 = "0".repeat(64);
        std::fs::write(
            snapshot_meta_path(&primary),
            serde_json::to_vec(&metadata).unwrap(),
        )
        .unwrap();
        for number in 0..130 {
            std::fs::copy(
                &primary,
                root.join(format!(
                    "mail.sqlite3.bak.20000101_00{:02}{:02}",
                    number / 60,
                    number % 60,
                )),
            )
            .unwrap();
        }
        let policy = PeriodicBackupPolicy {
            // Exercise the item bound deterministically, independently of
            // build optimization or machine speed.
            rotation_budget: Duration::from_secs(3600),
            ..PeriodicBackupPolicy::new(&root, 3)
        };
        let wall_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let now = Instant::now();
        let mut schedule = AutomaticBackupSchedule::default();
        backup_budget::with_admission(&primary, |admission| {
            let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                &primary,
                BackupKind::Proactive,
                wall_now,
            )
            .unwrap()
            .unwrap();
            assert!(run_with_backup_lease(
                &primary,
                &mut schedule,
                || now,
                Some(policy),
                admission.unwrap(),
                lease,
                |_, _, _| panic!("an unfinished pin search cannot reserve a repair or export"),
            ));
            Ok(())
        })
        .unwrap();
        assert_eq!(schedule.consecutive_failures(), 0);
        assert_eq!(
            schedule.retry_remaining(now),
            schedule::BACKUP_RETENTION_DEFERRED_RETRY
        );
        assert_eq!(
            crate::backup_rotation::inspect_storage_backups(&primary)
                .unwrap()
                .artifact_count,
            131
        );
        let journal = root.join("mail.sqlite3.automatic-backup-state");
        let journal_before = std::fs::read(&journal).unwrap();
        let due = next_rotation_continuation(&primary).expect("unfinished sweep schedules cleanup");
        assert!(run_rotation_continuation_if_due(
            &primary,
            due,
            true,
            false,
            || {
                let report = policy.rotate(&primary, None)?;
                assert!(report.completed_pin_search_without_match, "{report:?}");
                assert!(!report.work_deferred(), "{report:?}");
                assert!(!report.admission_refused, "{report:?}");
                assert_eq!(
                    report.evicted(),
                    0,
                    "negative search evidence cannot delete"
                );
                Ok(report)
            },
        ));
        assert_eq!(next_rotation_continuation(&primary), None);
        assert_eq!(std::fs::read(&journal).unwrap(), journal_before);
        assert_eq!(std::fs::read(&primary).unwrap(), live);

        let day = 24 * 3600;
        backup_budget::with_admission(&primary, |admission| {
            let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                &primary,
                BackupKind::Proactive,
                wall_now + day,
            )
            .unwrap()
            .unwrap();
            assert!(
                !lease.retention_repair_spent(),
                "bounded work never consumed the repair token"
            );
            let mut restarted = AutomaticBackupSchedule::default();
            let produced = std::cell::Cell::new(0);
            assert!(run_with_backup_lease(
                &primary,
                &mut restarted,
                || now + Duration::from_secs(day),
                Some(policy),
                admission.unwrap(),
                lease,
                |kind, before_export, admission| {
                    produced.set(produced.get() + 1);
                    assert_eq!(kind, BackupKind::Verified);
                    publish_automatic_backup(&pool, policy, kind, before_export, admission)
                },
            ));
            assert_eq!(produced.get(), 1);
            assert_eq!(restarted.consecutive_failures(), 0);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            verified_snapshot_source_path(&primary).as_deref(),
            Some(backup.as_path())
        );
        let reopened = backup_journal::AutomaticBackupLease::try_begin_at(
            &primary,
            BackupKind::Proactive,
            wall_now + 2 * day,
        )
        .unwrap()
        .unwrap();
        assert!(
            reopened.retention_repair_spent(),
            "completion cannot replenish the one-shot allowance"
        );
        assert_eq!(std::fs::read(&primary).unwrap(), live);
    }

    #[cfg(unix)]
    fn retention_namespace_bytes(
        root: &Path,
    ) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
        walkdir::WalkDir::new(root)
            .min_depth(1)
            .into_iter()
            .map(|entry| {
                let entry = entry.unwrap();
                let path = entry.path().strip_prefix(root).unwrap().to_path_buf();
                let bytes = entry
                    .file_type()
                    .is_file()
                    .then(|| std::fs::read(entry.path()).unwrap());
                (path, bytes)
            })
            .collect()
    }

    #[cfg(unix)]
    fn replace_admitted_retention_parent(
        active: &Path,
        displaced: &Path,
        primary: &Path,
        live: &[u8],
    ) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
        std::fs::rename(active, displaced).unwrap();
        std::fs::create_dir(active).unwrap();
        std::fs::write(primary, live).unwrap();
        std::fs::copy(
            primary,
            mcp_agent_mail_db::snapshot::snapshot_bak_path(primary),
        )
        .unwrap();
        // A replacement actor legitimately publishes at the configured path.
        // Metadata from a differently named fixture would mask the lease bug.
        mcp_agent_mail_db::snapshot::record_snapshot_metadata(primary, 2_000_000_000_000_000)
            .unwrap();
        for day in 1..=9 {
            std::fs::copy(
                primary,
                active.join(format!("mail.sqlite3.bak.200001{day:02}_000000")),
            )
            .unwrap();
        }
        std::fs::create_dir_all(active.join("doctor/reclaimable/rotation-19991231T235959Z"))
            .unwrap();
        retention_namespace_bytes(active)
    }

    #[cfg(unix)]
    #[test]
    fn replaced_parent_blocks_coordinator_and_all_admitted_cleanup() {
        if !isolated_default_retention_child() {
            return;
        }
        for swap_during_producer in [false, true] {
            assert_replaced_parent_coordinator_cleanup(swap_during_producer);
        }
    }

    #[cfg(unix)]
    fn retention_parent_with_backlog(active: &Path) -> (PathBuf, DbPool, Vec<u8>) {
        std::fs::create_dir(active).unwrap();
        let (primary, pool) = retention_mailbox(active);
        let live = std::fs::read(&primary).unwrap();
        std::fs::copy(
            &primary,
            mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary),
        )
        .unwrap();
        mcp_agent_mail_db::snapshot::record_snapshot_metadata(&primary, 2_000_000_000_000_000)
            .unwrap();
        for day in 1..=3 {
            std::fs::copy(
                &primary,
                active.join(format!("mail.sqlite3.bak.200001{day:02}_000000")),
            )
            .unwrap();
        }
        (primary, pool, live)
    }

    #[cfg(unix)]
    fn assert_replaced_parent_coordinator_cleanup(swap_during_producer: bool) {
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let active = root.join("active");
        let displaced = root.join("displaced");
        let replacement = root.join("replacement");
        let (primary, pool, live) = retention_parent_with_backlog(&active);
        let policy = PeriodicBackupPolicy::new(&active, 3);
        let now = Instant::now();
        let wall_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "1")],
            || {
                backup_budget::with_admission(&primary, |admission| {
                    let admission = admission.unwrap();
                    let mut lease = backup_journal::AutomaticBackupLease::try_begin_at(
                        &primary,
                        BackupKind::Verified,
                        wall_now,
                    )
                    .unwrap()
                    .unwrap();
                    lease.reserve_retention_repair().unwrap();
                    let mut foreign = (!swap_during_producer).then(|| {
                        replace_admitted_retention_parent(&active, &displaced, &primary, &live)
                    });
                    let mut called = false;
                    let mut schedule = AutomaticBackupSchedule::default();
                    assert!(run_with_backup_lease(
                        &primary,
                        &mut schedule,
                        || now,
                        Some(policy),
                        admission,
                        lease,
                        |kind, before_export, admitted| {
                            assert!(
                                swap_during_producer,
                                "stale admission must precede the producer"
                            );
                            called = true;
                            foreign = Some(replace_admitted_retention_parent(
                                &active, &displaced, &primary, &live,
                            ));
                            // The actual pool rejects its changed authority;
                            // its post-producer cleanup must use the old token.
                            let result = publish_automatic_backup(
                                &pool,
                                policy,
                                kind,
                                before_export,
                                admitted,
                            );
                            assert!(result.is_err());
                            result
                        },
                    ));
                    assert_eq!(called, swap_during_producer);
                    assert_eq!(schedule.consecutive_failures(), 1);
                    let foreign = foreign.unwrap();
                    assert_eq!(retention_namespace_bytes(&active), foreign);
                    // Journal-deferred and journal-error branches share this
                    // admitted cleanup boundary and must preserve the token.
                    rotate_after_backup_admission_refusal(&primary, Some(policy), Some(admission));
                    assert_eq!(retention_namespace_bytes(&active), foreign);
                    assert!(!active.join("mail.sqlite3.automatic-backup-state").exists());
                    let reopened = backup_journal::AutomaticBackupLease::try_begin_at(
                        &displaced.join("mail.sqlite3"),
                        BackupKind::Verified,
                        wall_now + 86_400,
                    )
                    .unwrap()
                    .unwrap();
                    assert_eq!(reopened.retention_repair_spent(), !swap_during_producer);
                    drop(reopened);
                    std::fs::rename(&active, &replacement).unwrap();
                    std::fs::rename(&displaced, &active).unwrap();
                    let resumed = policy.rotate(&primary, Some(admission)).unwrap();
                    assert!(!resumed.admission_refused, "{resumed:?}");
                    assert_eq!(resumed.deleted, 1, "{resumed:?}");
                    assert_eq!(retention_namespace_bytes(&replacement), foreign);
                    assert_eq!(std::fs::read(&primary).unwrap(), live);
                    Ok(())
                })
                .unwrap();
            },
        );
    }

    /// Records the fields of every event at `warn` or louder, the levels a
    /// default-configured server prints.
    #[derive(Clone, Default)]
    struct WarnCapture(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    struct WarnFields(String);

    impl tracing::field::Visit for WarnFields {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write as _;

            write!(self.0, "{}={value:?} ", field.name()).unwrap();
        }
    }

    impl tracing::Subscriber for WarnCapture {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = WarnFields(String::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[test]
    fn newest_images_removed_by_retention_are_reported_as_a_warning() {
        let quiet = crate::backup_rotation::RotateReport {
            deleted: 2,
            ..Default::default()
        };
        let shortened = crate::backup_rotation::RotateReport {
            deleted: 2,
            window_images_deleted: 2,
            ..Default::default()
        };
        let capture = WarnCapture::default();
        tracing::subscriber::with_default(capture.clone(), || {
            report_backup_rotation(&quiet, "ordinary pass");
            report_backup_rotation(&shortened, "shortened pass");
        });
        let warnings = capture.0.lock().unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("window_images_deleted=2"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("shortened pass"), "{warnings:?}");
    }

    #[test]
    fn opaque_reader_inventory_is_reported_at_the_default_warning_level() {
        let ordinary = crate::backup_rotation::RotateReport {
            deleted: 1,
            bytes_deleted: 4096,
            bytes_reclaimed: 4096,
            ..Default::default()
        };
        let opaque = crate::backup_rotation::RotateReport {
            deleted: 1,
            bytes_deleted: 4096,
            unlinks_with_unobserved_readers: 1,
            bytes_unlinked_with_unobserved_readers: 4096,
            ..Default::default()
        };
        let capture = WarnCapture::default();
        tracing::subscriber::with_default(capture.clone(), || {
            report_backup_rotation(&ordinary, "observable pass");
            report_backup_rotation(&opaque, "opaque pass");
        });
        let warnings = capture.0.lock().unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("unlinks_with_unobserved_readers=1"),
            "{warnings:?}"
        );
        assert!(
            warnings[0].contains("bytes_unlinked_with_unobserved_readers=4096"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("bytes_reclaimed=0"), "{warnings:?}");
        assert!(warnings[0].contains("bytes_deleted=4096"), "{warnings:?}");
        assert!(warnings[0].contains("opaque pass"), "{warnings:?}");
    }

    /// A pass with refusals must keep backups moving, and it may spend the
    /// newest images on that only where removing them reopens publication.
    #[cfg(unix)]
    #[test]
    fn publication_follows_a_pass_with_refusals() {
        use mcp_agent_mail_db::snapshot::{
            latest_verified_snapshot, record_snapshot_metadata, snapshot_bak_path,
        };
        use std::os::unix::fs::MetadataExt as _;

        if !isolated_default_retention_child() {
            return;
        }
        // A sibling test's exiting process hides its descriptors for a moment,
        // so only a table that stays hidden can excuse this test.
        let observable = (0..60).any(|_| {
            let observable = owner_processes_fully_observable();
            if !observable {
                std::thread::sleep(Duration::from_millis(50));
            }
            observable
        });
        if !observable {
            eprintln!("not asserting publication: a process of this user hides its open files");
            return;
        }
        for (stuck, refusals_clear) in [(6_u32, false), (6, true), (4, false)] {
            let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
            let (primary, pool) = retention_mailbox(&root);
            let slot = snapshot_bak_path(&primary);
            std::fs::copy(&primary, &slot).unwrap();
            let published = record_snapshot_metadata(&primary, 1_700_000_000_000_000).unwrap();
            let image = |day: u32| root.join(format!("mail.sqlite3.bak.2000010{day}_000000"));
            let refused: Vec<PathBuf> = (1..=stuck).map(image).collect();
            for path in &refused {
                std::fs::write(path, b"interrupted export").unwrap();
            }
            let newest = [8, 9].map(image);
            for path in &newest {
                std::fs::copy(&primary, path).unwrap();
            }

            // The count limit is 6: the slot, the refused images and the two
            // newest. Removing those two only helps while 5 or fewer remain.
            let reopens = stuck < 5;
            let report =
                crate::backup_rotation::rotate_storage_backups(&root, &primary, 3).unwrap();
            assert_eq!(
                report.window_images_deleted,
                if reopens { 2 } else { 0 },
                "{report:?}"
            );
            assert_eq!(newest.iter().all(|path| !path.exists()), reopens);
            assert_eq!(
                crate::backup_rotation::admit_periodic_publication(&root, &primary, 3).is_ok(),
                reopens,
                "stuck={stuck}"
            );

            if refusals_clear {
                for path in &refused {
                    std::fs::copy(&primary, path).unwrap();
                }
            }
            let slot_before = std::fs::metadata(&slot).unwrap().ino();
            let mut schedule = AutomaticBackupSchedule::default();
            assert!(run_automatic_backup_under(
                &pool,
                unhurried(&root),
                &mut schedule
            ));
            assert_eq!(schedule.consecutive_failures(), 0);
            assert_ne!(
                std::fs::metadata(&slot).unwrap().ino(),
                slot_before,
                "stuck={stuck} refusals_clear={refusals_clear}: no new image followed the pass"
            );
            // Ordinary admission's first hour is a proactive refresh. Only the
            // over-budget repair is verified.
            let next = latest_verified_snapshot(&primary).expect("a verified snapshot remains");
            assert_eq!(
                next.created_us > published.created_us,
                !reopens && !refusals_clear,
                "stuck={stuck} refusals_clear={refusals_clear}"
            );
        }
    }

    /// Backups stopping is the worse failure, so it has its own default-level
    /// line once the one repair export is spent.
    #[cfg(unix)]
    #[test]
    fn stopped_backups_are_reported_as_a_warning() {
        use mcp_agent_mail_db::snapshot::{record_snapshot_metadata, snapshot_bak_path};

        if !isolated_default_retention_child() {
            return;
        }
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let (primary, pool) = retention_mailbox(&root);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        record_snapshot_metadata(&primary, 1_700_000_000_000_000).unwrap();
        for day in 1..=6 {
            std::fs::write(
                root.join(format!("mail.sqlite3.bak.2000010{day}_000000")),
                b"interrupted export",
            )
            .unwrap();
        }
        let policy = PeriodicBackupPolicy::new(&root, 3);
        let start = Instant::now();
        let wall_start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut schedule = AutomaticBackupSchedule::default();
        let capture = WarnCapture::default();
        let (mut seen, mut finished, mut stopped) = (0, 0_usize, 0);
        tracing::subscriber::with_default(capture.clone(), || {
            for hour in 0..48_u64 {
                let now = start + Duration::from_secs(hour * 3600);
                let requested = schedule.next_attempt(now).expect("this attempt is due");
                backup_budget::with_admission(&primary, |admission| {
                    let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                        &primary,
                        requested,
                        wall_start + hour * 3600,
                    )
                    .unwrap()
                    .expect("no other exporter");
                    run_with_backup_lease(
                        &primary,
                        &mut schedule,
                        || now,
                        Some(policy),
                        admission.unwrap(),
                        lease,
                        |kind, before_export, admission| {
                            publish_automatic_backup(&pool, policy, kind, before_export, admission)
                        },
                    );
                    Ok(())
                })
                .unwrap();
                let lines = capture.0.lock().unwrap().clone();
                // A slow disk can use up a pass's second before it has checked
                // every image. Such a pass continues next time and has nothing
                // to report yet.
                let deferred = lines[seen..].iter().any(|line| {
                    line.contains("before automatic publication")
                        && line.contains("work_deferred=true")
                });
                seen = lines.len();
                finished += usize::from(!deferred);
                stopped = lines
                    .iter()
                    .filter(|line| line.contains("automatic backups have stopped"))
                    .count();
                // The first finished pass takes the repair export. Every one
                // after it must say that backups have stopped.
                assert_eq!(stopped, finished.saturating_sub(1), "{lines:?}");
                if stopped == 2 {
                    break;
                }
            }
        });
        assert_eq!(stopped, 2, "{:?}", capture.0.lock().unwrap());
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn unpublished_automatic_attempts_reclaim_below_quota_and_preserve_verified_recovery() {
        use std::io::{Read as _, Write as _};

        if !isolated_default_retention_child() {
            return;
        }
        for verified in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let (primary, pool) = retention_mailbox(&root);
            let live = std::fs::read(&primary).unwrap();
            let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
            std::fs::copy(&primary, &backup).unwrap();
            let metadata = mcp_agent_mail_db::snapshot::record_snapshot_metadata(
                &primary,
                chrono::Utc::now().timestamp_micros(),
            )
            .unwrap();
            for day in 1..=4 {
                std::fs::copy(
                    &primary,
                    root.join(format!("mail.sqlite3.bak.200001{day:02}_000000")),
                )
                .unwrap();
            }

            let mut expected_prefix = live.clone();
            let mut source = std::fs::OpenOptions::new()
                .write(true)
                .open(&primary)
                .unwrap();
            let expected_source_bytes = if verified {
                // Failed live verification cannot replace the existing
                // recovery generation or authorize deleting uncertain data.
                source.write_all(b"broken!!").unwrap();
                expected_prefix[..8].copy_from_slice(b"broken!!");
                u64::try_from(live.len()).unwrap()
            } else {
                // A sparse length equal to the entire filesystem guarantees
                // the real export headroom check refuses before staging,
                // without consuming the filesystem's free blocks.
                let bytes = fs2::total_space(&root).unwrap();
                assert!(bytes > u64::try_from(live.len()).unwrap());
                source.set_len(bytes).unwrap();
                bytes
            };
            source.sync_all().unwrap();
            drop(source);
            let policy = PeriodicBackupPolicy::new(&root, 3);
            crate::backup_rotation::admit_periodic_publication(&root, &primary, policy.keep)
                .expect("this refusal must occur below the automatic count and byte quota");
            assert_eq!(
                crate::backup_rotation::inspect_storage_backups(&primary)
                    .unwrap()
                    .artifact_count,
                5
            );
            assert!(!root.join("doctor/reclaimable").exists());

            let now = Instant::now();
            let mut schedule = AutomaticBackupSchedule::default();
            if verified {
                schedule.request_verified();
            }
            let kind = if verified {
                BackupKind::Verified
            } else {
                BackupKind::Proactive
            };
            let followups = run_admitted_backup_with(
                &primary,
                &mut schedule,
                || now,
                Some(policy),
                |actual_kind, before_export, admission| {
                    assert_eq!(actual_kind, kind);
                    let result = publish_automatic_backup(
                        &pool,
                        policy,
                        actual_kind,
                        before_export,
                        admission,
                    );
                    if verified {
                        assert_eq!(
                            result,
                            Ok(false),
                            "failed live verification must skip export"
                        );
                    } else {
                        let error = result.as_ref().unwrap_err();
                        assert!(error.contains("bytes are free"), "{error}");
                        assert!(error.contains("at least"), "{error}");
                    }
                    result
                },
            );
            assert_eq!(followups, !verified);
            assert_eq!(schedule.consecutive_failures(), u32::from(!verified));
            assert_eq!(
                schedule.retry_remaining(now),
                schedule::BACKUP_RETRY_INITIAL
            );
            assert_eq!(schedule.next_attempt(now), None);
            assert_eq!(
                schedule.next_attempt(now + schedule::BACKUP_RETRY_INITIAL),
                Some(kind)
            );

            assert_eq!(
                crate::backup_rotation::inspect_storage_backups(&primary)
                    .unwrap()
                    .artifact_count,
                3,
                "unsuccessful attempts must reclaim the two superseded generations"
            );
            for day in 1..=4 {
                assert_eq!(
                    root.join(format!("mail.sqlite3.bak.200001{day:02}_000000"))
                        .exists(),
                    day >= 3
                );
            }
            assert!(
                !root.join("doctor/reclaimable").exists(),
                "reclamation must release bytes rather than stage another copy"
            );
            assert!(std::fs::read_dir(&root).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".mcp-agent-mail-proactive-backup-")
            }));
            assert_eq!(std::fs::read(&backup).unwrap(), live);
            assert_eq!(
                mcp_agent_mail_db::snapshot::read_snapshot_metadata(&primary),
                Some(metadata),
                "neither failed producer nor cleanup can replace verified authority"
            );
            assert!(
                mcp_agent_mail_db::pool::sqlite_recovery_candidate_passes_full_integrity_check(
                    &backup
                )
                .unwrap()
            );
            assert_eq!(
                std::fs::metadata(&primary).unwrap().len(),
                expected_source_bytes
            );
            // Never read the sparse source in full; its original prefix also
            // proves the failed verification's corruption evidence survived.
            let mut retained_prefix = vec![0_u8; expected_prefix.len()];
            std::fs::File::open(&primary)
                .unwrap()
                .read_exact(&mut retained_prefix)
                .unwrap();
            assert_eq!(retained_prefix, expected_prefix);
        }
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn refused_automatic_admission_reclaims_safe_backlog_without_export() {
        use std::os::unix::fs::PermissionsExt as _;

        if !isolated_default_retention_child() {
            return;
        }
        for malformed_journal in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let (primary, _pool) = retention_mailbox(&root);
            let live = std::fs::read(&primary).unwrap();
            let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
            std::fs::copy(&primary, &backup).unwrap();
            let metadata = mcp_agent_mail_db::snapshot::record_snapshot_metadata(
                &primary,
                chrono::Utc::now().timestamp_micros(),
            )
            .unwrap();
            for generation in 0..140 {
                std::fs::copy(
                    &primary,
                    root.join(format!(
                        "mail.sqlite3.bak.20000101_00{:02}{:02}",
                        generation / 60,
                        generation % 60,
                    )),
                )
                .unwrap();
            }
            let history = root.join("doctor/reclaimable/rotation-19991231T235959Z");
            std::fs::create_dir_all(&history).unwrap();
            for second in 0..20 {
                std::fs::copy(
                    &primary,
                    history.join(format!("mail.sqlite3.bak.19990101_0000{second:02}")),
                )
                .unwrap();
            }
            let journal = root.join("mail.sqlite3.automatic-backup-state");
            let evidence = b"interrupted automatic operation: inspect before retrying";
            let mut stages = Vec::new();
            if malformed_journal {
                std::fs::write(&journal, evidence).unwrap();
                std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o600)).unwrap();
            } else {
                for ordinal in 0..3 {
                    let stage = root.join(format!(".mcp-agent-mail-proactive-backup-{ordinal:06}"));
                    std::fs::create_dir(&stage).unwrap();
                    let payload = stage.join("snapshot.sqlite3");
                    std::fs::write(&payload, evidence).unwrap();
                    stages.push(payload);
                }
            }
            let reader = std::fs::File::open(root.join("mail.sqlite3.bak.authority.lock")).unwrap();
            fs2::FileExt::try_lock_shared(&reader).unwrap();
            let mut reader = Some(reader);
            let policy = unhurried(&root);
            let start = Instant::now();
            let mut schedule = AutomaticBackupSchedule::default();
            schedule.request_verified();
            for pass in 0..3 {
                let now = start + Duration::from_secs(pass * 24 * 3600);
                assert!(run_admitted_backup_with(
                    &primary,
                    &mut schedule,
                    || now,
                    Some(policy),
                    |_, _, _| panic!("refused admission must never enter an exporter"),
                ));
                if malformed_journal {
                    assert_eq!(schedule.consecutive_failures(), 0);
                    assert_eq!(std::fs::read(&journal).unwrap(), evidence);
                    assert_eq!(schedule.next_attempt(now), Some(BackupKind::Verified));
                } else {
                    assert_eq!(u64::from(schedule.consecutive_failures()), pass + 1);
                    assert_eq!(
                        schedule.retry_remaining(now),
                        schedule::BACKUP_RETRY_INITIAL.saturating_mul(1_u32 << pass),
                        "cleanup must preserve the staging refusal's existing backoff"
                    );
                    assert!(
                        !journal.exists(),
                        "staging refusal cannot mint a repair intent"
                    );
                    for stage in &stages {
                        assert_eq!(std::fs::read(stage).unwrap(), evidence);
                    }
                }
                let historical_count = match std::fs::read_dir(&history) {
                    Ok(entries) => entries.map(Result::unwrap).count(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                    Err(error) => panic!("failed to inspect retained history: {error}"),
                };
                let remaining = crate::backup_rotation::inspect_storage_backups(&primary)
                    .unwrap()
                    .artifact_count
                    + historical_count;
                match pass {
                    0 => {
                        assert_eq!(remaining, 161, "active readers retain every generation");
                        drop(reader.take());
                    }
                    1 => assert!(
                        (4..161).contains(&remaining),
                        "one bounded pass must make progress and leave work: {remaining}"
                    ),
                    _ => {
                        assert_eq!(remaining, 3, "later refused attempts finish reclamation");
                        assert!(!history.exists(), "reclaimed history leaves no empty batch");
                    }
                }
                assert_eq!(std::fs::read(&primary).unwrap(), live);
                assert_eq!(std::fs::read(&backup).unwrap(), live);
                assert_eq!(
                    mcp_agent_mail_db::snapshot::read_snapshot_metadata(&primary),
                    Some(metadata.clone()),
                    "cleanup cannot replace the verified recovery generation"
                );
            }
            assert!(
                mcp_agent_mail_db::pool::sqlite_recovery_candidate_passes_full_integrity_check(
                    &backup
                )
                .unwrap()
            );
            crate::backup_rotation::admit_periodic_publication(&root, &primary, policy.keep)
                .expect("reclamation must release capacity, not move backups to another directory");
        }
    }

    #[cfg(unix)]
    #[test]
    fn default_retention_repairs_large_backlogs_without_verification_authority() {
        if !isolated_default_retention_child() {
            return;
        }
        for stale_metadata in [false, true] {
            let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
            let (primary, pool) = retention_mailbox(&root);
            let live = std::fs::read(&primary).unwrap();
            let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
            std::fs::copy(&primary, &backup).unwrap();
            if stale_metadata {
                let mut metadata = mcp_agent_mail_db::snapshot::record_snapshot_metadata(
                    &primary,
                    1_700_000_000_000_000,
                )
                .unwrap();
                // A valid old claim whose exact generation is no longer in
                // the candidate namespace must not deadlock its own refresh.
                metadata.snapshot_sha256 = "0".repeat(64);
                std::fs::write(
                    mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary),
                    serde_json::to_vec(&metadata).unwrap(),
                )
                .unwrap();
            }
            for second in 0..50 {
                std::fs::copy(
                    &primary,
                    root.join(format!("mail.sqlite3.bak.20000101_0000{second:02}")),
                )
                .unwrap();
            }
            let staged = root.join("doctor/reclaimable/rotation-19991231T235959Z");
            std::fs::create_dir_all(&staged).unwrap();
            for second in 0..20 {
                std::fs::copy(
                    &primary,
                    staged.join(format!("mail.sqlite3.bak.19990101_0000{second:02}")),
                )
                .unwrap();
            }
            assert!(
                crate::backup_rotation::admit_periodic_publication(&root, &primary, 3).is_err()
            );
            let mut schedule = AutomaticBackupSchedule::default();
            assert!(run_automatic_backup(&pool, &root, &mut schedule));
            assert_eq!(schedule.consecutive_failures(), 0);
            assert_eq!(
                mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).as_deref(),
                Some(backup.as_path()),
                "an over-budget proactive request must publish one real verified repair"
            );
            // Every removal looks for readers in all processes, so a pass can
            // reach its time limit first. It then has to be continued.
            if crate::backup_rotation::admit_periodic_publication(&root, &primary, 3).is_err() {
                assert!(
                    next_rotation_continuation(&primary).is_some(),
                    "retention that ran out of time must continue in the background"
                );
                let report = unhurried(&root).rotate(&primary, None).unwrap();
                assert!(report.evicted() > 0, "{report:?}");
                assert!(!report.work_deferred(), "{report:?}");
            }
            crate::backup_rotation::admit_periodic_publication(&root, &primary, 3)
                .expect("the repair must reclaim enough history for normal publication");
            assert!(
                crate::backup_rotation::inspect_storage_backups(&primary)
                    .unwrap()
                    .artifact_count
                    <= 4
            );
            assert!(
                !staged.exists(),
                "repair reclaims payloads and the empty batch"
            );
            assert_eq!(std::fs::read(&primary).unwrap(), live);
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_v0330_snapshot_metadata_no_longer_strands_a_backup_backlog() {
        // GH#355: a sidecar written by v0.3.30 (no schema, size or SHA-256)
        // parked rotation and made every verified backup fail, while each
        // proactive refresh renamed one more `.bak.<timestamp>` aside.
        use mcp_agent_mail_db::snapshot::{
            SnapshotMetadataState, snapshot_bak_path, snapshot_meta_path, snapshot_metadata_state,
        };
        if !isolated_default_retention_child() {
            return;
        }
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let (primary, pool) = retention_mailbox(&root);
        let live = std::fs::read(&primary).unwrap();
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let metadata = snapshot_meta_path(&primary);
        let legacy = serde_json::to_vec_pretty(&serde_json::json!({
            "created_us": 1_789_546_475_731_049_i64,
            "integrity_verified": true,
            "integrity_kind": "integrity_check",
            "schema_version": 1,
            "row_counts": {"agents": 21, "messages": 5257},
            "source_path": primary.to_str().unwrap(),
            "snapshot_path": backup.to_str().unwrap(),
            "binary_version": "0.3.30"
        }))
        .unwrap();
        std::fs::write(&metadata, &legacy).unwrap();
        for second in 0..50 {
            std::fs::copy(
                &primary,
                root.join(format!("mail.sqlite3.bak.20000101_0000{second:02}")),
            )
            .unwrap();
        }
        // Only the producer's own strict generations may ever be removed.
        let untouched = [
            root.join("mail.sqlite3.manual-backup-20000101_000000"),
            root.join("mail.sqlite3.bak.20000101"),
            root.join("operator-notes.txt"),
        ];
        for path in &untouched {
            std::fs::copy(&primary, path).unwrap();
        }
        assert_eq!(
            snapshot_metadata_state(&primary).unwrap(),
            SnapshotMetadataState::Legacy
        );
        let before = crate::backup_rotation::periodic_backup_footprint(&root, &primary, 3).unwrap();
        assert_eq!(before.images, 51);
        assert!(before.publication_refused());
        assert!(crate::backup_rotation::admit_periodic_publication(&root, &primary, 3).is_err());

        // Startup rotation alone cannot pin a generation from this record.
        let startup = crate::backup_rotation::rotate_storage_backups(&root, &primary, 3).unwrap();
        assert_eq!(startup.evicted(), 0);
        assert_eq!(
            crate::backup_rotation::periodic_backup_footprint(&root, &primary, 3)
                .unwrap()
                .images,
            51
        );

        let mut schedule = AutomaticBackupSchedule::default();
        assert!(run_automatic_backup_under(
            &pool,
            unhurried(&root),
            &mut schedule
        ));
        assert_eq!(schedule.consecutive_failures(), 0);
        assert_eq!(
            snapshot_metadata_state(&primary).unwrap(),
            SnapshotMetadataState::Current
        );
        assert_eq!(
            mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).as_deref(),
            Some(backup.as_path()),
            "one verified repair must supersede the legacy record"
        );
        let preserved = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("mail.sqlite3.bak.meta.json.legacy-")
            })
            .collect::<Vec<_>>();
        assert_eq!(preserved.len(), 1);
        assert_eq!(std::fs::read(&preserved[0]).unwrap(), legacy);

        // The cycle published at most the one repair generation.
        let after = crate::backup_rotation::periodic_backup_footprint(&root, &primary, 3).unwrap();
        assert!(after.images <= before.images + 1, "{after:?}");
        if owner_processes_fully_observable() {
            assert!(after.images <= 4, "{after:?}");
            assert!(!after.publication_refused(), "{after:?}");
            crate::backup_rotation::admit_periodic_publication(&root, &primary, 3)
                .expect("ordinary automatic backups resume");
        } else {
            eprintln!(
                "not asserting the drain: a process of this user hides its open files, so the reclamation reader proof refuses every deletion"
            );
        }
        for path in &untouched {
            assert_eq!(std::fs::read(path).unwrap(), live, "{}", path.display());
        }
        assert_eq!(std::fs::read(&primary).unwrap(), live);
    }

    #[cfg(unix)]
    #[test]
    fn failed_repair_after_real_publication_cannot_mint_more_backup_generations() {
        if !isolated_default_retention_child() {
            return;
        }
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let (primary, pool) = retention_mailbox(&root);
        let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let live = std::fs::read(&primary).unwrap();
        for second in 0..50 {
            std::fs::copy(
                &primary,
                root.join(format!("mail.sqlite3.bak.20000101_0000{second:02}")),
            )
            .unwrap();
        }
        let metadata = mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary);
        let evidence = b"unresolved snapshot metadata must remain recoverable";
        std::fs::write(&metadata, evidence).unwrap();
        let mut schedule = AutomaticBackupSchedule::default();
        assert!(run_automatic_backup(&pool, &root, &mut schedule));
        assert_eq!(schedule.consecutive_failures(), 1);
        let after_attempt = crate::backup_rotation::inspect_storage_backups(&primary)
            .unwrap()
            .artifact_count;
        assert_eq!(
            after_attempt, 52,
            "the one reserved repair really published before metadata refusal"
        );
        let policy = PeriodicBackupPolicy::new(&root, 3);
        let wall_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for restart in 1..=12 {
            let mut restarted = AutomaticBackupSchedule::default();
            let future = wall_now + restart * 24 * 3600;
            let monotonic = Instant::now() + Duration::from_secs(restart * 24 * 3600);
            backup_budget::with_admission(&primary, |admission| {
                let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                    &primary,
                    BackupKind::Verified,
                    future,
                )
                .unwrap()
                .expect("elapsed backoff permits inspecting the spent repair reservation");
                assert!(run_with_backup_lease(
                    &primary,
                    &mut restarted,
                    || monotonic,
                    Some(policy),
                    admission.unwrap(),
                    lease,
                    |_, _, _| panic!("a restarted over-budget repair must not enter any exporter"),
                ));
                Ok(())
            })
            .unwrap();
            assert_eq!(restarted.consecutive_failures(), 1);
            assert_eq!(
                crate::backup_rotation::inspect_storage_backups(&primary)
                    .unwrap()
                    .artifact_count,
                after_attempt
            );
            assert_eq!(std::fs::read(&metadata).unwrap(), evidence);
        }
        assert_eq!(std::fs::read(&primary).unwrap(), live);
        assert!(
            mcp_agent_mail_db::pool::sqlite_recovery_candidate_passes_full_integrity_check(&backup)
                .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn active_snapshot_reader_defers_repair_without_spending_export_allowance() {
        if !isolated_default_retention_child() {
            return;
        }
        for reader_arrives_during_producer in [false, true] {
            let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
            let (primary, pool) = retention_mailbox(&root);
            let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
            std::fs::copy(&primary, &backup).unwrap();
            let mut metadata = mcp_agent_mail_db::snapshot::record_snapshot_metadata(
                &primary,
                1_700_000_000_000_000,
            )
            .unwrap();
            metadata.snapshot_sha256 = "0".repeat(64);
            std::fs::write(
                mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary),
                serde_json::to_vec(&metadata).unwrap(),
            )
            .unwrap();
            for second in 0..50 {
                std::fs::copy(
                    &primary,
                    root.join(format!("mail.sqlite3.bak.20000101_0000{second:02}")),
                )
                .unwrap();
            }
            let acquire_reader = || {
                // Hold the real shared snapshot-authority protocol together
                // with the reader's open backup inode through its work.
                let authority =
                    std::fs::File::open(root.join("mail.sqlite3.bak.authority.lock")).unwrap();
                fs2::FileExt::try_lock_shared(&authority).unwrap();
                (authority, std::fs::File::open(&backup).unwrap())
            };
            let reader = (!reader_arrives_during_producer).then(acquire_reader);
            let policy = unhurried(&root);
            let wall_now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let now = Instant::now();
            let mut schedule = AutomaticBackupSchedule::default();
            backup_budget::with_admission(&primary, |admission| {
                let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                    &primary,
                    BackupKind::Proactive,
                    wall_now,
                )
                .unwrap()
                .unwrap();
                assert!(run_with_backup_lease(
                    &primary,
                    &mut schedule,
                    || now,
                    Some(policy),
                    admission.unwrap(),
                    lease,
                    |kind, before_export, admission| {
                        assert!(reader_arrives_during_producer);
                        let reader = acquire_reader();
                        let result =
                            publish_automatic_backup(&pool, policy, kind, before_export, admission);
                        assert!(
                            result.is_err(),
                            "active reader must defer the real exporter"
                        );
                        drop(reader);
                        result
                    },
                ));
                Ok(())
            })
            .unwrap();
            assert_eq!(schedule.consecutive_failures(), 1);
            assert_eq!(
                crate::backup_rotation::inspect_storage_backups(&primary)
                    .unwrap()
                    .artifact_count,
                51,
                "neither preflight nor late reader contention starts an export"
            );
            drop(reader);

            let mut restarted = AutomaticBackupSchedule::default();
            backup_budget::with_admission(&primary, |admission| {
                let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                    &primary,
                    BackupKind::Verified,
                    wall_now + 24 * 3600,
                )
                .unwrap()
                .unwrap();
                assert!(run_with_backup_lease(
                    &primary,
                    &mut restarted,
                    || now + Duration::from_secs(24 * 3600),
                    Some(policy),
                    admission.unwrap(),
                    lease,
                    |kind, before_export, admission| {
                        publish_automatic_backup(&pool, policy, kind, before_export, admission)
                    },
                ));
                Ok(())
            })
            .unwrap();
            assert_eq!(restarted.consecutive_failures(), 0);
            assert_eq!(
                mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).as_deref(),
                Some(backup.as_path()),
                "reader release must permit the still-unused repair export"
            );
            crate::backup_rotation::admit_periodic_publication(&root, &primary, 3)
                .expect("the real repair restores bounded ordinary publication");
        }
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn repeated_hourly_real_publication_keeps_verified_recovery_and_disk_usage_bounded() {
        use std::os::unix::fs::MetadataExt as _;

        if !isolated_default_retention_child() {
            return;
        }
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let (primary, pool) = retention_mailbox(&root);
        let live = std::fs::read(&primary).unwrap();
        let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
        // Every pass below has to finish, also on a busy machine.
        let policy = unhurried(&root);
        let start = Instant::now();
        let wall_start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // The current slot and these two resident generations fill keep=3.
        // Each older historical image below must therefore be outside the
        // shared window before the test requires its payload to be reclaimed.
        for generation in ["20010101_000000", "20010102_000000"] {
            std::fs::copy(
                &primary,
                root.join(format!("mail.sqlite3.bak.{generation}")),
            )
            .unwrap();
        }
        let mut schedule = AutomaticBackupSchedule::default();
        schedule.request_verified();
        let mut last_verified_us = 0;
        let reclaimable = root.join("doctor/reclaimable");
        std::fs::create_dir_all(&reclaimable).unwrap();
        for hour in 0..24 {
            if hour != 0 {
                // Export filenames use the real clock at second resolution.
                // Preserve that real safety margin while advancing the two
                // scheduling clocks by an hour, without forging metadata.
                std::thread::sleep(Duration::from_millis(1_100));
            }
            // Model old move-only installations continuously supplying a
            // native historical generation. Reclaiming its payload must not
            // leave one new directory inode behind after each real export.
            let historical = reclaimable.join(format!("rotation-20000101T{hour:02}0000Z"));
            std::fs::create_dir(&historical).unwrap();
            std::fs::copy(
                &primary,
                historical.join(format!("mail.sqlite3.bak.20000101_{hour:02}0000")),
            )
            .unwrap();
            let now = start + Duration::from_secs(hour * 3600);
            let requested = schedule.next_attempt(now).expect("hourly work is due");
            assert_eq!(requested, BackupKind::Verified);
            backup_budget::with_admission(&primary, |admission| {
                let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                    &primary,
                    requested,
                    wall_start + hour * 3600,
                )
                .unwrap()
                .expect("hourly journal admission");
                assert_eq!(lease.kind(), BackupKind::Verified);
                assert!(run_with_backup_lease(
                    &primary,
                    &mut schedule,
                    || now,
                    Some(policy),
                    admission.unwrap(),
                    lease,
                    |kind, before_export, admission| {
                        publish_automatic_backup(&pool, policy, kind, before_export, admission)
                    },
                ));
                Ok(())
            })
            .unwrap();
            assert_eq!(schedule.consecutive_failures(), 0);
            let verified = mcp_agent_mail_db::snapshot::latest_verified_snapshot(&primary)
                .expect("every real publication must advance verified authority");
            assert!(verified.created_us > last_verified_us);
            last_verified_us = verified.created_us;
            assert_eq!(
                mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).as_deref(),
                Some(backup.as_path())
            );
            let inventory = crate::backup_rotation::inspect_storage_backups(&primary).unwrap();
            let current = std::fs::metadata(&backup).unwrap();
            assert!(inventory.artifact_count <= 4, "hour {hour}: {inventory:?}");
            assert!(inventory.resident_bytes <= current.len() * 4);
            let blocks: u64 = inventory
                .artifacts
                .iter()
                .map(|artifact| std::fs::metadata(&artifact.path).unwrap().blocks())
                .sum();
            assert!(blocks <= current.blocks() * 4);
            assert!(
                std::fs::read_dir(&reclaimable).unwrap().next().is_none(),
                "hour {hour}: historical payloads and their empty directory inodes must both be reclaimed"
            );
            assert_eq!(std::fs::read(&primary).unwrap(), live);
            crate::backup_rotation::admit_periodic_publication(&root, &primary, policy.keep)
                .expect("normal publication remains within count and byte budgets");
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn automatic_admission_allows_real_proactive_and_verified_publication() {
        for (verified, old_count) in [(false, 4), (true, 4), (false, 50), (true, 50)] {
            let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
            let database_dir = root.join("database");
            let storage_root = root.join("archive");
            std::fs::create_dir(&database_dir).unwrap();
            std::fs::create_dir(&storage_root).unwrap();
            let primary = database_dir.join("mail.sqlite3");
            let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(primary.to_str().unwrap())
                .expect("create real canonical mailbox");
            conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                .expect("initialize real mailbox schema");
            conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
                .unwrap();
            drop(conn);
            let pool = mcp_agent_mail_db::create_pool(&DbPoolConfig {
                database_url: format!("sqlite:///{}", primary.display()),
                storage_root: Some(storage_root.clone()),
                ..DbPoolConfig::default()
            })
            .expect("create real backup pool");
            let before = std::fs::read(&primary).unwrap();
            let old_backups: Vec<_> = (0..old_count)
                .map(|index| {
                    let path =
                        database_dir.join(format!("mail.sqlite3.bak.20000101_0000{index:02}"));
                    std::fs::copy(&primary, &path).unwrap();
                    path
                })
                .collect();
            let unrelated = database_dir.join("other.sqlite3.bak.20000101_000000");
            std::fs::write(&unrelated, b"another mailbox backup").unwrap();
            let mut schedule = AutomaticBackupSchedule::default();
            if verified {
                schedule.request_verified();
            }
            let published = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[
                    ("AM_BACKUP_KEEP_COUNT", "3"),
                    ("AM_BACKUP_ROTATION_DELETE", "0"),
                ],
                || {
                    // Fifty images may not fit into the usual second of a busy machine.
                    let policy = PeriodicBackupPolicy {
                        rotation_budget: Duration::from_secs(3600),
                        ..PeriodicBackupPolicy::new(
                            &storage_root,
                            crate::backup_rotation::resolved_keep_per_kind(),
                        )
                    };
                    run_automatic_backup_under(&pool, policy, &mut schedule)
                },
            );
            assert!(published);
            let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
            if old_count == 50 {
                assert!(
                    !backup.exists(),
                    "over-budget move-only retention must refuse the real producer"
                );
                assert_eq!(std::fs::read(&primary).unwrap(), before);
                assert_eq!(schedule.consecutive_failures(), 1);
                let resident = crate::backup_rotation::inspect_storage_backups(&primary)
                    .unwrap()
                    .artifact_count;
                let staged: usize = std::fs::read_dir(storage_root.join("doctor/reclaimable"))
                    .unwrap()
                    .map(|entry| std::fs::read_dir(entry.unwrap().path()).unwrap().count())
                    .sum();
                assert_eq!(
                    resident + staged,
                    50,
                    "admission must preserve every historical image"
                );
                continue;
            }
            assert!(
                backup.is_file(),
                "the real producer must publish, not merely return best-effort success"
            );
            assert!(
                mcp_agent_mail_db::pool::sqlite_recovery_candidate_passes_full_integrity_check(
                    &backup
                )
                .expect("independent strict canonical snapshot validation")
            );
            assert_eq!(
                mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary).is_file(),
                verified
            );
            if verified {
                assert_eq!(
                    mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).as_deref(),
                    Some(backup.as_path()),
                    "rotation must preserve the newly published verified authority"
                );
            }
            let resident_backups = std::fs::read_dir(&database_dir)
                .unwrap()
                .map(|entry| entry.unwrap())
                .filter(|entry| {
                    crate::backup_rotation::classify_backup_file(
                        primary.file_name().unwrap(),
                        &entry.file_name(),
                    ) == Some(crate::backup_rotation::BackupKind::ManualBackup)
                })
                .count();
            assert_eq!(
                resident_backups, 3,
                "rotation must run before this call returns"
            );
            let quarantines: Vec<_> = std::fs::read_dir(storage_root.join("doctor/reclaimable"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(quarantines.len(), 1);
            let quarantine = &quarantines[0];
            assert_eq!(std::fs::read_dir(quarantine).unwrap().count(), 2);
            for original in old_backups {
                let retained = if original.is_file() {
                    original
                } else {
                    quarantine.join(original.file_name().unwrap())
                };
                assert_eq!(
                    std::fs::read(retained).unwrap(),
                    before,
                    "every old backup must remain available byte-for-byte"
                );
            }
            assert_eq!(std::fs::read(unrelated).unwrap(), b"another mailbox backup");
            assert_eq!(
                std::fs::read(&primary).unwrap(),
                before,
                "backup admission and rotation must not alter live bytes"
            );
            assert_eq!(schedule.consecutive_failures(), 0);
        }
    }

    #[test]
    fn skipped_or_failed_automatic_backups_reclaim_without_changing_completion() {
        let now = Instant::now();
        for producer_result in [Ok(false), Err("export refused".to_string())] {
            let failed = producer_result.is_err();
            let mut schedule = AutomaticBackupSchedule::default();
            schedule.request_verified();
            let rotated = std::cell::Cell::new(false);
            let followups = run_automatic_backup_with(
                &mut schedule,
                || now,
                |_| {
                    rotate_after_backup_attempt_with(producer_result, || {
                        rotated.set(true);
                        Ok(crate::backup_rotation::RotateReport::default())
                    })
                },
            );
            assert!(
                rotated.get(),
                "cleanup must not depend on a new publication"
            );
            assert_eq!(
                followups, failed,
                "preserve the existing producer-result contract"
            );
            assert!(schedule.next_attempt(now).is_none());
        }
    }

    #[test]
    fn rotation_failure_preserves_every_automatic_backup_outcome() {
        let now = Instant::now();
        for outcome in [
            Ok(true),
            Ok(false),
            Err("original export refusal".to_string()),
        ] {
            let mut actual = AutomaticBackupSchedule::default();
            let mut expected = AutomaticBackupSchedule::default();
            actual.request_verified();
            expected.request_verified();
            let expected_followups =
                run_automatic_backup_with(&mut expected, || now, |_| outcome.clone());
            let rotated = std::cell::Cell::new(false);
            let actual_followups = run_automatic_backup_with(
                &mut actual,
                || now,
                |_| {
                    let result = rotate_after_backup_attempt_with(outcome.clone(), || {
                        rotated.set(true);
                        Err(std::io::Error::other("retention unavailable"))
                    });
                    assert_eq!(result, outcome, "retain the exact original producer result");
                    result
                },
            );
            assert!(rotated.get());
            assert_eq!(actual_followups, expected_followups);
            assert_eq!(
                actual.consecutive_failures(),
                expected.consecutive_failures()
            );
            assert_eq!(actual.retry_remaining(now), expected.retry_remaining(now));
            assert_eq!(actual.next_attempt(now), expected.next_attempt(now));
            assert_eq!(
                actual.next_attempt(now + schedule::BACKUP_RETRY_MAX),
                expected.next_attempt(now + schedule::BACKUP_RETRY_MAX)
            );
        }
    }

    #[cfg(unix)]
    fn assert_retention_repair_restart_admission(
        root: &Path,
        primary: &Path,
        reclaimed: &Path,
        wall_now: u64,
        now: Instant,
    ) {
        let policy = PeriodicBackupPolicy::new(root, 3);
        let next_day = 24 * 3600;
        backup_budget::with_admission(primary, |admission| {
            let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                primary,
                BackupKind::Verified,
                wall_now + next_day,
            )
            .unwrap()
            .unwrap();
            assert!(
                lease.retention_repair_spent(),
                "completion and post-attempt inventory cannot replenish a repair"
            );
            // If the next inventory is full again, the persisted reservation
            // must still prevent another repair.
            std::fs::copy(primary, reclaimed).unwrap();
            let mut schedule = AutomaticBackupSchedule::default();
            assert!(run_with_backup_lease(
                primary,
                &mut schedule,
                || now + Duration::from_secs(next_day),
                Some(policy),
                admission.unwrap(),
                lease,
                |_, _, _| panic!("a spent repair cannot export into renewed pressure"),
            ));
            Ok(())
        })
        .unwrap();

        // A later attempt with genuine ordinary capacity must still clear
        // the allowance and reach its producer.
        std::fs::remove_file(reclaimed).unwrap();
        backup_budget::with_admission(primary, |admission| {
            let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                primary,
                BackupKind::Verified,
                wall_now + 2 * next_day,
            )
            .unwrap()
            .unwrap();
            assert!(lease.retention_repair_spent());
            let mut schedule = AutomaticBackupSchedule::default();
            let mut produced = false;
            assert!(run_with_backup_lease(
                primary,
                &mut schedule,
                || now + Duration::from_secs(2 * next_day),
                Some(policy),
                admission.unwrap(),
                lease,
                |_, before_export, _| {
                    produced = true;
                    before_export().unwrap();
                    Ok(true)
                },
            ));
            assert!(produced);
            let reopened = backup_journal::AutomaticBackupLease::try_begin_at(
                primary,
                BackupKind::Verified,
                wall_now + 3 * next_day,
            )
            .unwrap()
            .unwrap();
            assert!(!reopened.retention_repair_spent());
            Ok(())
        })
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn post_attempt_cleanup_cannot_replenish_retention_repair_allowance() {
        use crate::backup_rotation::{RotateReport, RotationFailure};

        for outcome in [
            Ok(true),
            Ok(false),
            Err("original export refusal".to_string()),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let (primary, _pool) = retention_mailbox(&root);
            let live = std::fs::read(&primary).unwrap();
            let candidates: Vec<_> = (1..=6)
                .map(|day| root.join(format!("mail.sqlite3.bak.2000010{day}_000000")))
                .collect();
            for path in &candidates {
                std::fs::copy(&primary, path).unwrap();
            }
            let policy = PeriodicBackupPolicy::new(&root, 3);
            let wall_now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let now = Instant::now();
            mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("AM_BACKUP_ROTATION_DELETE", "1")],
                || {
                    // Six images fill ordinary admission. No verified pin is
                    // installed, so real retention preserves them and asks for
                    // the single over-budget repair export instead.
                    backup_budget::with_admission(&primary, |admission| {
                        let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                            &primary,
                            BackupKind::Proactive,
                            wall_now,
                        )
                        .unwrap()
                        .unwrap();
                        let mut schedule = AutomaticBackupSchedule::default();
                        let followups = run_with_backup_lease(
                            &primary,
                            &mut schedule,
                            || now,
                            Some(policy),
                            admission.unwrap(),
                            lease,
                            |kind, before_export, _| {
                                assert_eq!(kind, BackupKind::Verified);
                                before_export().unwrap();
                                // The producer result and sync-failure receipt
                                // are injected at the coordinator seam. The
                                // journal, inventory, unlink and reopen are
                                // real; namespace tests separately exercise
                                // the directory-sync fault boundary.
                                std::fs::remove_file(&candidates[0]).unwrap();
                                let report = RotateReport {
                                    admission_refused: true,
                                    unconfirmed_deletions: 1,
                                    bytes_unconfirmed_deletions: live.len() as u64,
                                    failures: vec![RotationFailure {
                                        source: candidates[0].clone(),
                                        rename_completed: false,
                                        deletion_completed: true,
                                        reader_inventory_incomplete: false,
                                        requested_destination: None,
                                        error: "unlink completed; directory durability unconfirmed"
                                            .to_owned(),
                                    }],
                                    ..Default::default()
                                };
                                let result =
                                    rotate_after_backup_attempt_with(outcome.clone(), || {
                                        Ok(report)
                                    });
                                assert_eq!(result, outcome);
                                result
                            },
                        );
                        assert_eq!(followups, outcome != Ok(false));
                        Ok(())
                    })
                    .unwrap();
                    crate::backup_rotation::admit_periodic_publication(&root, &primary, 3)
                        .expect("the unconfirmed unlink creates apparent capacity");

                    assert_retention_repair_restart_admission(
                        &root,
                        &primary,
                        &candidates[0],
                        wall_now,
                        now,
                    );
                },
            );
            assert_eq!(std::fs::read(&primary).unwrap(), live);
            for path in &candidates[1..] {
                assert_eq!(std::fs::read(path).unwrap(), live);
            }
        }
    }

    // GH#288: fingerprint + backoff for standing integrity defects.
    #[test]
    fn standing_defect_log_warns_on_transition_and_suppresses_repeats() {
        let mut log = StandingDefectLog::default();
        let msg = "integrity_check detected corruption (3): page 7 is never used";

        let first = log
            .observe("integrity_check", msg)
            .expect("first observation must warn");
        assert!(first.new_detection);
        assert_eq!(first.observations, 1);

        // Identical defect inside the re-warn window: suppressed to debug.
        assert!(log.observe("integrity_check", msg).is_none());
        assert!(log.observe("integrity_check", msg).is_none());

        // Different message ⇒ different fingerprint ⇒ fresh WARN transition.
        let changed = log
            .observe("integrity_check", "page 9 is cross-linked")
            .expect("changed fingerprint must warn");
        assert!(changed.new_detection);

        // Phases dedupe independently.
        let other_phase = log
            .observe("quick_check", msg)
            .expect("first observation in a new phase must warn");
        assert!(other_phase.new_detection);
    }

    #[test]
    fn standing_defect_log_clear_makes_recurrence_a_fresh_transition() {
        let mut log = StandingDefectLog::default();
        let msg = "page 7 is never used";
        assert!(log.observe("integrity_check", msg).is_some());
        assert!(log.observe("integrity_check", msg).is_none());

        log.clear("integrity_check");
        let again = log
            .observe("integrity_check", msg)
            .expect("recurrence after a passing cycle must warn again");
        assert!(again.new_detection);
    }

    #[test]
    fn standing_defect_rewarn_reminder_reports_observation_count() {
        let mut log = StandingDefectLog::default();
        let msg = "page 7 is never used";
        assert!(log.observe("integrity_check", msg).is_some());
        assert!(log.observe("integrity_check", msg).is_none());
        // Force the reminder cadence to elapse. checked_sub: on a host with
        // less monotonic-clock history than the cadence this is
        // unrepresentable — skip rather than panic.
        let Some(past) = Instant::now().checked_sub(Duration::from_secs(
            STANDING_DEFECT_REWARN_INTERVAL_SECS + 1,
        )) else {
            return;
        };
        log.entries
            .get_mut("integrity_check")
            .expect("entry must exist")
            .last_warn = past;
        let reminder = log
            .observe("integrity_check", msg)
            .expect("elapsed cadence must re-warn");
        assert!(!reminder.new_detection);
        assert_eq!(reminder.observations, 3);
    }

    // GH#288: the guard must not promise a breaker-blocked reconstruct.
    #[test]
    fn recovery_availability_note_reports_breaker_recorded_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("standing-defect.sqlite3");
        std::fs::write(&db_path, b"not a database").expect("write fixture");

        assert!(
            recovery_availability_note(&db_path).contains("admission-controlled reconstruct"),
            "no breaker sidecar must keep the default promise wording"
        );

        let state = mcp_agent_mail_db::recovery_breaker::RecoveryBreakerState {
            schema: 1,
            db_fingerprint: mcp_agent_mail_db::recovery_breaker::fingerprint_db(&db_path),
            consecutive_failures: 1,
            last_failure_unix: 1_787_807_828,
            last_failure_reason:
                "archive reconstruction failed: reservations produced 220 rows but only 215 \
                 unique stable keys; refusing ambiguous recovery"
                    .to_string(),
            tripped: false,
            attempt_in_progress: false,
        };
        mcp_agent_mail_db::recovery_breaker::store(&db_path, &state).expect("store breaker");

        let note = recovery_availability_note(&db_path);
        assert!(
            note.contains("recovery unavailable"),
            "recorded breaker failure must flip the wording: {note}"
        );
        assert!(note.contains("215 unique stable keys"), "note: {note}");
    }

    #[test]
    fn cross_count_healthy_file_reports_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cross-count.sqlite3");
        let conn =
            mcp_agent_mail_db::DbConn::open_file(path.display().to_string()).expect("open db file");
        conn.execute_raw("CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("create table");
        conn.execute_raw("CREATE INDEX idx_agents_name ON agents(name)")
            .expect("create index");
        conn.execute_raw("INSERT INTO agents (name) VALUES ('BlueLake')")
            .expect("insert row");
        mcp_agent_mail_db::close_db_conn(conn, "cross-count test");

        assert!(
            run_index_table_cross_count(&path)
                .expect("healthy cross-count probe must complete")
                .is_none(),
            "healthy database must not report a cross-count desync"
        );
    }

    #[cfg(all(not(target_arch = "wasm32"), any(unix, windows)))]
    #[test]
    fn cross_count_read_only_drop_does_not_checkpoint_live_wal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cross-count-read-only-drop.sqlite3");
        let conn = mcp_agent_mail_db::DbConn::open_file(path.to_string_lossy().as_ref())
            .expect("open cross-count WAL fixture");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("initialize cross-count WAL fixture");
        conn.execute_raw("PRAGMA journal_mode = WAL;")
            .expect("enable cross-count fixture WAL mode");
        conn.execute_raw("PRAGMA wal_autocheckpoint = 0;")
            .expect("disable cross-count fixture autocheckpoint");
        conn.execute_raw("CREATE TABLE cross_count_drop_sentinel(value INTEGER NOT NULL);")
            .expect("create cross-count checkpoint sentinel");
        conn.execute_raw("INSERT INTO cross_count_drop_sentinel(value) VALUES (1);")
            .expect("write cross-count checkpoint sentinel");
        // Ordinary writer Drop deliberately leaves committed WAL frames for
        // the read-only observer teardown below to preserve.
        drop(conn);

        let wal_path = path.with_file_name(format!(
            "{}-wal",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        let primary_before = std::fs::read(&path).expect("snapshot cross-count primary");
        let wal_before = std::fs::read(&wal_path).expect("snapshot cross-count WAL");
        assert!(
            wal_before.len() > mcp_agent_mail_db::pool::SQLITE_WAL_HEADER_BYTES as usize,
            "fixture must retain committed frames that a checkpointing close would consume"
        );

        let observer = open_index_table_cross_count_connection(&path)
            .expect("open strict read-only WAL observer");
        let mismatches =
            mcp_agent_mail_db::integrity::index_table_cross_count(&observer, CROSS_COUNT_TABLES)
                .expect("the real read-only WAL probe must execute successfully");
        assert!(
            mismatches.is_empty(),
            "healthy read-only WAL probe found mismatches: {mismatches:?}"
        );
        drop(observer);

        assert!(
            run_index_table_cross_count(&path)
                .expect("healthy WAL cross-count probe must complete")
                .is_none(),
            "healthy cross-count fixture must not report desync"
        );
        assert_eq!(
            std::fs::read(&path).expect("read cross-count primary after observer"),
            primary_before,
            "read-only cross-count teardown must not checkpoint frames into the primary"
        );
        assert_eq!(
            std::fs::read(&wal_path).expect("read cross-count WAL after observer"),
            wal_before,
            "read-only cross-count teardown must not checkpoint or truncate the WAL"
        );
    }

    #[test]
    fn cross_count_missing_file_reports_unavailable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("never-created.sqlite3");
        let error = run_index_table_cross_count(&path)
            .expect_err("an unopenable database must not become a completed clean probe");
        assert!(error.contains("cross-count read-only open failed"));
        assert!(
            !path.exists(),
            "the failed observer must not create a database"
        );
    }

    #[test]
    fn cross_count_guarded_read_only_open_refuses_damaged_family_under_nonclean_breaker_authority()
    {
        fn snapshot_namespace(
            root: &Path,
        ) -> std::collections::BTreeMap<std::ffi::OsString, Vec<u8>> {
            std::fs::read_dir(root)
                .expect("list cross-count fixture namespace")
                .map(|entry| {
                    let entry = entry.expect("read cross-count fixture entry");
                    let name = entry.file_name();
                    let bytes =
                        std::fs::read(entry.path()).expect("read cross-count fixture bytes");
                    (name, bytes)
                })
                .collect()
        }

        for breaker_kind in ["malformed", "tripped"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir
                .path()
                .join(format!("cross-count-{breaker_kind}.sqlite3"));
            let conn =
                mcp_agent_mail_db::CanonicalDbConn::open_file(path.to_string_lossy().as_ref())
                    .expect("create healthy cross-count primary");
            conn.execute_raw("PRAGMA journal_mode = DELETE;")
                .expect("detach cross-count fixture WAL mode");
            conn.execute_raw("CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)")
                .expect("create cross-count fixture table");
            conn.execute_raw("CREATE INDEX idx_agents_name ON agents(name)")
                .expect("create cross-count fixture index");
            conn.execute_raw("INSERT INTO agents (name) VALUES ('BlueLake')")
                .expect("insert cross-count fixture row");
            drop(conn);

            // Materialize a real FrankenSQLite namespace sidecar pair
            // (-fsqlite-ns-gate/-fsqlite-ns-use): strict read-only admission
            // refuses a namespace-less family before it ever reaches the
            // breaker-authority proof this test exists to exercise.
            {
                let franken = mcp_agent_mail_db::DbConn::open_file(path.to_string_lossy().as_ref())
                    .expect("open cross-count fixture with franken engine");
                let _ = franken.query_sync("SELECT count(*) FROM agents", &[]);
                mcp_agent_mail_db::close_db_conn(franken, "cross-count namespace fixture");
            }

            let wal_path = path.with_file_name(format!(
                "{}-wal",
                path.file_name().unwrap_or_default().to_string_lossy()
            ));
            let shm_path = path.with_file_name(format!(
                "{}-shm",
                path.file_name().unwrap_or_default().to_string_lossy()
            ));
            std::fs::write(&wal_path, b"truncated-cross-count-wal")
                .expect("write damaged cross-count WAL");
            std::fs::write(&shm_path, b"cross-count-shm").expect("write cross-count SHM");
            assert!(
                mcp_agent_mail_db::wal_classify::classify_wal_sidecar(&path)
                    .state
                    .is_damaged(),
                "the cross-count fixture must exercise damaged-family admission"
            );

            let breaker_path = mcp_agent_mail_db::recovery_breaker::breaker_sidecar_path(&path);
            match breaker_kind {
                "malformed" => {
                    std::fs::write(&breaker_path, b"malformed cross-count breaker authority")
                        .expect("write malformed cross-count breaker");
                    assert!(
                        mcp_agent_mail_db::recovery_breaker::load(&path).is_err(),
                        "malformed fixture must be rejected as durable authority"
                    );
                }
                "tripped" => {
                    let state = mcp_agent_mail_db::recovery_breaker::RecoveryBreakerState {
                        schema: 1,
                        db_fingerprint: mcp_agent_mail_db::recovery_breaker::fingerprint_db(&path),
                        consecutive_failures:
                            mcp_agent_mail_db::recovery_breaker::DEFAULT_MAX_CONSECUTIVE_FAILURES,
                        last_failure_unix: i64::MAX,
                        last_failure_reason: "cross-count fixture is circuit-broken".to_string(),
                        tripped: true,
                        attempt_in_progress: false,
                    };
                    mcp_agent_mail_db::recovery_breaker::store(&path, &state)
                        .expect("store tripped cross-count breaker");
                    assert_eq!(
                        mcp_agent_mail_db::recovery_breaker::load(&path)
                            .expect("load tripped cross-count breaker"),
                        Some(state),
                        "tripped fixture must retain exact-primary breaker authority"
                    );
                }
                _ => unreachable!(),
            }

            let namespace_before = snapshot_namespace(dir.path());
            let error = match open_index_table_cross_count_connection(&path) {
                Ok(conn) => {
                    drop(conn);
                    panic!("cross-count guarded read-only open must refuse the suspect family");
                }
                Err(error) => error,
            };
            let expected_refusal = match breaker_kind {
                "malformed" => "durable recovery authority is malformed or unreadable",
                "tripped" => "durable recovery authority is nonclean",
                _ => unreachable!(),
            };
            assert!(
                error.to_string().contains(expected_refusal),
                "unexpected cross-count refusal for {breaker_kind}: {error}"
            );
            assert!(
                run_index_table_cross_count(&path).is_err(),
                "the aggregate must report unavailable evidence for a refused family"
            );
            assert_eq!(
                snapshot_namespace(dir.path()),
                namespace_before,
                "cross-count refusal must preserve every exact family/breaker byte and name for {breaker_kind}"
            );
        }
    }

    #[test]
    fn full_check_interval_disabled_when_zero() {
        let mut config = Config::from_env();
        config.integrity_check_interval_hours = 0;
        assert!(full_check_interval(&config).is_none());
    }

    #[test]
    fn full_check_interval_has_minimum_floor() {
        let mut config = Config::from_env();
        config.integrity_check_interval_hours = 1;
        assert_eq!(
            full_check_interval(&config),
            Some(Duration::from_secs(MIN_FULL_CHECK_INTERVAL_SECS))
        );
    }

    #[test]
    fn quick_interval_matches_default() {
        assert_eq!(
            quick_check_interval(&Config::default()),
            Duration::from_secs(DEFAULT_QUICK_CHECK_INTERVAL_SECS)
        );
    }

    #[test]
    #[allow(clippy::duration_suboptimal_units)]
    fn full_check_interval_large_value() {
        let mut config = Config::from_env();
        config.integrity_check_interval_hours = 24;
        assert_eq!(
            full_check_interval(&config),
            Some(Duration::from_secs(86_400))
        );
    }

    #[test]
    fn full_check_interval_small_value_clamped_to_minimum() {
        // Even sub-hour values get clamped to MIN_FULL_CHECK_INTERVAL_SECS
        let mut config = Config::from_env();
        config.integrity_check_interval_hours = 1; // 1 hour = 3600s >= 3600s minimum
        let interval = full_check_interval(&config).unwrap();
        assert!(interval.as_secs() >= MIN_FULL_CHECK_INTERVAL_SECS);
    }

    #[test]
    fn full_check_interval_saturating_mul_no_overflow() {
        let mut config = Config::from_env();
        config.integrity_check_interval_hours = u64::MAX;
        // saturating_mul should not panic
        let interval = full_check_interval(&config);
        assert!(interval.is_some());
        assert!(interval.unwrap().as_secs() >= MIN_FULL_CHECK_INTERVAL_SECS);
    }

    #[test]
    fn quick_check_interval_is_5_minutes() {
        assert_eq!(quick_check_interval(&Config::default()).as_secs(), 300);
    }

    #[test]
    fn full_check_due_respects_attempt_throttle() {
        let mut config = Config::from_env();
        config.integrity_check_interval_hours = 1;
        let interval = full_check_interval(&config);
        assert!(!full_check_due(&config, interval, Some(Instant::now())));
    }

    #[test]
    fn full_check_due_uses_last_attempt_not_last_success() {
        let mut config = Config::from_env();
        config.integrity_check_interval_hours = 1;
        let interval = full_check_interval(&config);
        let stale_success = Instant::now()
            .checked_sub(Duration::from_secs(MIN_FULL_CHECK_INTERVAL_SECS + 1))
            .expect("stale success timestamp");
        assert!(
            full_check_due(&config, interval, Some(stale_success)),
            "an old successful full check should make another attempt due"
        );

        let attempted_at = Instant::now();
        assert!(
            !full_check_due(&config, interval, Some(attempted_at)),
            "a recent failed attempt should still throttle the next full check"
        );
    }

    #[test]
    fn failed_quick_cycle_skips_full_check_and_maintenance() {
        let full_calls = std::cell::Cell::new(0_u8);
        let maintenance_calls = std::cell::Cell::new(0_u8);
        let mut gate = FullVerificationGate::default();

        let followed_up = run_integrity_followups(
            false,
            true,
            &mut gate,
            Instant::now,
            || {
                full_calls.set(full_calls.get() + 1);
                true
            },
            |_| {
                maintenance_calls.set(maintenance_calls.get() + 1);
                true
            },
        );

        assert!(!followed_up);
        assert!(gate.is_required());
        assert_eq!(full_calls.get(), 0, "failed quick verdict must be terminal");
        assert_eq!(
            maintenance_calls.get(),
            0,
            "failed quick verdict must block every mutating maintenance path"
        );
    }

    #[test]
    fn failed_due_full_cycle_skips_maintenance() {
        let full_calls = std::cell::Cell::new(0_u8);
        let maintenance_calls = std::cell::Cell::new(0_u8);
        let mut gate = FullVerificationGate::default();

        let followed_up = run_integrity_followups(
            true,
            true,
            &mut gate,
            Instant::now,
            || {
                full_calls.set(full_calls.get() + 1);
                false
            },
            |_| {
                maintenance_calls.set(maintenance_calls.get() + 1);
                true
            },
        );

        assert!(!followed_up);
        assert!(gate.is_required());
        assert_eq!(
            full_calls.get(),
            1,
            "a due full check must run exactly once"
        );
        assert_eq!(
            maintenance_calls.get(),
            0,
            "failed full verdict must block mutating maintenance"
        );
    }

    #[test]
    fn passing_integrity_verdicts_run_only_due_followups() {
        let full_calls = std::cell::Cell::new(0_u8);
        let maintenance_calls = std::cell::Cell::new(0_u8);
        let mut gate = FullVerificationGate::default();

        assert!(run_integrity_followups(
            true,
            false,
            &mut gate,
            Instant::now,
            || {
                full_calls.set(full_calls.get() + 1);
                true
            },
            |full_completed| {
                assert!(!full_completed);
                maintenance_calls.set(maintenance_calls.get() + 1);
                true
            },
        ));
        assert_eq!(
            full_calls.get(),
            0,
            "a non-due full check must stay skipped"
        );
        assert_eq!(maintenance_calls.get(), 1);

        assert!(run_integrity_followups(
            true,
            true,
            &mut gate,
            Instant::now,
            || {
                full_calls.set(full_calls.get() + 1);
                true
            },
            |full_completed| {
                assert!(full_completed);
                maintenance_calls.set(maintenance_calls.get() + 1);
                true
            },
        ));
        assert_eq!(full_calls.get(), 1);
        assert_eq!(maintenance_calls.get(), 2);
    }

    #[test]
    fn failed_full_cycle_remains_blocking_on_later_quick_success() {
        let start = Instant::now();
        let mut gate = FullVerificationGate::default();
        assert!(!run_integrity_followups(
            true,
            true,
            &mut gate,
            || start,
            || false,
            |_| panic!("failed full check must block all writes"),
        ));
        assert!(!run_integrity_followups(
            true,
            false,
            &mut gate,
            || start + Duration::from_secs(60),
            || panic!("full retry must respect its delay"),
            |_| panic!("a quick pass cannot erase the previous full failure"),
        ));
        assert!(gate.is_required());
        let full_calls = std::cell::Cell::new(0);
        assert!(run_integrity_followups(
            true,
            false,
            &mut gate,
            || start + Duration::from_secs(300),
            || {
                full_calls.set(full_calls.get() + 1);
                true
            },
            |full_completed| {
                assert!(full_completed);
                true
            },
        ));
        assert_eq!(full_calls.get(), 1);
        assert!(!gate.is_required());
    }

    #[test]
    fn failed_quick_cycle_requires_a_full_check_even_without_a_schedule() {
        let now = Instant::now();
        let mut gate = FullVerificationGate::default();
        assert!(!run_integrity_followups(
            false,
            false,
            &mut gate,
            || now,
            || panic!("quick failure is terminal for this cycle"),
            |_| panic!("quick failure must block writes"),
        ));
        let verified = std::cell::Cell::new(false);
        assert!(run_integrity_followups(
            true,
            false,
            &mut gate,
            || now,
            || {
                verified.set(true);
                true
            },
            |full_completed| {
                assert!(full_completed && verified.get());
                true
            },
        ));
    }

    #[test]
    fn followup_invalidation_requires_fresh_full_evidence_next_cycle() {
        let now = Instant::now();
        let mut gate = FullVerificationGate::default();
        assert!(!run_integrity_followups(
            true,
            false,
            &mut gate,
            || now,
            || panic!("initial full check was not due"),
            |_| false,
        ));
        assert!(gate.is_required());
        assert!(!run_integrity_followups(
            true,
            false,
            &mut gate,
            || now,
            || false,
            |_| panic!("invalidated evidence must not authorize writes"),
        ));
    }

    #[test]
    fn backup_dispatch_uses_one_shared_window_and_retries_pending_verified_work() {
        let now = Instant::now();
        let mut schedule = AutomaticBackupSchedule::default();
        assert!(run_automatic_backup_with(
            &mut schedule,
            || now,
            |kind| {
                assert_eq!(kind, BackupKind::Proactive);
                Err("export failed; unique staging path one".to_string())
            }
        ));
        schedule.request_verified();
        assert!(run_automatic_backup_with(
            &mut schedule,
            || now + Duration::from_secs(300),
            |_| panic!("verified route must not bypass proactive failure backoff"),
        ));
        assert!(!run_automatic_backup_with(
            &mut schedule,
            || now + Duration::from_secs(900),
            |kind| {
                assert_eq!(kind, BackupKind::Verified);
                Ok(false)
            },
        ));
        assert_eq!(schedule.consecutive_failures(), 1);
        assert!(run_automatic_backup_with(
            &mut schedule,
            || now + Duration::from_secs(1800),
            |kind| {
                assert_eq!(kind, BackupKind::Verified);
                Ok(true)
            },
        ));
        assert_eq!(schedule.consecutive_failures(), 0);
        assert_eq!(
            schedule.next_attempt(now + Duration::from_secs(1800)),
            Some(BackupKind::Proactive)
        );
    }

    #[test]
    fn automatic_backup_failure_delay_starts_after_the_producer_finishes() {
        let started = Instant::now();
        let clock = std::cell::Cell::new(started);
        let mut schedule = AutomaticBackupSchedule::default();
        assert!(run_automatic_backup_with(
            &mut schedule,
            || clock.get(),
            |_| {
                clock.set(started + Duration::from_secs(3600));
                Err("slow failed export".to_string())
            },
        ));
        assert!(schedule.next_attempt(clock.get()).is_none());
        assert_eq!(
            schedule.retry_remaining(clock.get()),
            Duration::from_secs(900)
        );
    }

    #[test]
    fn real_collation_mismatch_blocks_followup_writes_until_reindex() {
        use mcp_agent_mail_db::integrity::{
            CheckKind, details_indicate_ok, extract_check_details, index_table_cross_count,
        };

        let conn = mcp_agent_mail_db::CanonicalDbConn::open_memory().unwrap();
        conn.execute_raw(
            "CREATE TABLE guard_mail (id INTEGER PRIMARY KEY, body TEXT); \
             INSERT INTO guard_mail(body) VALUES ('Zebra'), ('apple'); \
             CREATE INDEX idx_guard_mail ON guard_mail(body); \
             CREATE TABLE guard_writes (id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        // Only this owned in-memory fixture is altered. The existing index
        // has BINARY key order; declaring NOCASE reproduces a real ordering
        // disagreement without missing rows, orphan pages, or shared roots.
        conn.execute_raw(
            "PRAGMA writable_schema=ON; \
             UPDATE sqlite_master SET sql= \
                 'CREATE INDEX idx_guard_mail ON guard_mail(body COLLATE NOCASE)' \
                 WHERE name='idx_guard_mail'; \
             PRAGMA writable_schema=OFF; PRAGMA schema_version=100;",
        )
        .unwrap();
        let quick_passes = || {
            let rows = conn.query_sync("PRAGMA quick_check", &[]).unwrap();
            details_indicate_ok(&extract_check_details(&rows, CheckKind::Quick))
        };
        let full_passes = || {
            let rows = conn.query_sync("PRAGMA integrity_check", &[]).unwrap();
            details_indicate_ok(&extract_check_details(&rows, CheckKind::Full))
        };
        assert!(quick_passes());
        assert_eq!(
            index_table_cross_count(&conn, &["guard_mail"]).unwrap(),
            Vec::new()
        );
        assert!(
            !full_passes(),
            "the full probe must detect actual key-order damage"
        );

        let start = Instant::now();
        let mut gate = FullVerificationGate::default();
        let mutating_followup = |_| {
            conn.execute_raw("INSERT INTO guard_writes DEFAULT VALUES")
                .unwrap();
            true
        };
        assert!(!run_integrity_followups(
            quick_passes(),
            true,
            &mut gate,
            || start,
            full_passes,
            mutating_followup,
        ));
        assert!(!run_integrity_followups(
            quick_passes(),
            false,
            &mut gate,
            || start + Duration::from_secs(300),
            full_passes,
            mutating_followup,
        ));
        let rows = conn
            .query_sync("SELECT count(*) AS c FROM guard_writes", &[])
            .unwrap();
        assert_eq!(rows[0].get_named::<i64>("c").unwrap(), 0);

        conn.execute_raw("REINDEX idx_guard_mail").unwrap();
        assert!(
            full_passes(),
            "the complete canonical scan must pass after repair"
        );
        assert!(run_integrity_followups(
            quick_passes(),
            false,
            &mut gate,
            || start + Duration::from_secs(900),
            full_passes,
            mutating_followup,
        ));
        let rows = conn
            .query_sync("SELECT count(*) AS c FROM guard_writes", &[])
            .unwrap();
        assert_eq!(rows[0].get_named::<i64>("c").unwrap(), 1);
    }

    #[test]
    fn defer_next_proactive_backup_is_one_shot() {
        SKIP_NEXT_PROACTIVE_BACKUP.store(false, Ordering::Release);
        assert!(!take_deferred_proactive_backup());
        defer_next_proactive_backup();
        assert!(take_deferred_proactive_backup());
        assert!(
            !take_deferred_proactive_backup(),
            "startup backup deferral should apply only once"
        );
    }

    #[test]
    fn resolve_integrity_guard_sqlite_path_prefers_absolute_candidate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let absolute_db = dir.path().join("integrity-guard.sqlite3");
        std::fs::write(&absolute_db, b"seed").expect("write absolute db");

        let relative_path = PathBuf::from(absolute_db.to_string_lossy().trim_start_matches('/'));
        assert!(
            !relative_path.exists(),
            "relative shadow path should be absent so integrity guard resolves the absolute candidate"
        );

        let mut config = Config::from_env();
        config.database_url = format!("sqlite:///{}", relative_path.display());

        let resolved =
            resolve_integrity_guard_sqlite_path(&config).expect("resolve integrity guard db path");
        assert_eq!(
            resolved, absolute_db,
            "integrity guard should monitor the resolved absolute candidate"
        );
    }

    #[test]
    fn handle_integrity_error_non_recoverable_does_not_update_timestamp() {
        let mut last_recovery: Option<Instant> = None;
        let tmp = tempfile::TempDir::new().unwrap();
        let sqlite_path = tmp.path().join("test.sqlite3");
        let storage_root = tmp.path().join("storage");

        // "connection reset" is NOT a recoverable error
        handle_integrity_error(
            "test",
            "connection reset by peer",
            &sqlite_path,
            &storage_root,
            &mut last_recovery,
        );

        assert!(
            last_recovery.is_none(),
            "non-recoverable error should not set last_recovery_attempt"
        );
    }

    #[test]
    fn handle_integrity_error_recoverable_sets_timestamp() {
        let mut last_recovery: Option<Instant> = None;
        let tmp = tempfile::TempDir::new().unwrap();
        let sqlite_path = tmp.path().join("test.sqlite3");
        let storage_root = tmp.path().join("storage");

        // "database disk image is malformed" IS a recoverable error
        handle_integrity_error(
            "test",
            "database disk image is malformed",
            &sqlite_path,
            &storage_root,
            &mut last_recovery,
        );

        assert!(
            last_recovery.is_some(),
            "recoverable error should set last_recovery_attempt"
        );
    }

    #[test]
    fn handle_integrity_error_throttles_rapid_recovery() {
        let mut last_recovery: Option<Instant> = Some(Instant::now());
        let tmp = tempfile::TempDir::new().unwrap();
        let sqlite_path = tmp.path().join("test.sqlite3");
        let storage_root = tmp.path().join("storage");

        let before = last_recovery;

        // Second call immediately after should be throttled
        handle_integrity_error(
            "test",
            "database disk image is malformed",
            &sqlite_path,
            &storage_root,
            &mut last_recovery,
        );

        // Timestamp should NOT have been updated (throttled)
        assert_eq!(
            last_recovery.map(|i| i.elapsed().as_millis() < 100),
            before.map(|i| i.elapsed().as_millis() < 100),
            "recovery should be throttled within RECOVERY_MIN_INTERVAL_SECS"
        );
    }

    #[test]
    fn handle_integrity_error_various_recoverable_messages() {
        let recoverable_msgs = [
            "database disk image is malformed",
            "Database Disk Image Is Malformed", // case-insensitive
            "malformed database schema - broken_table",
            "file is not a database",
            "out of memory",
            "cursor stack is empty",
            "internal error",
            "no healthy backup was found",
        ];
        for msg in &recoverable_msgs {
            let mut last_recovery: Option<Instant> = None;
            let tmp = tempfile::TempDir::new().unwrap();
            let sqlite_path = tmp.path().join("test.sqlite3");
            let storage_root = tmp.path().join("storage");

            handle_integrity_error("test", msg, &sqlite_path, &storage_root, &mut last_recovery);

            assert!(
                last_recovery.is_some(),
                "'{msg}' should be classified as recoverable"
            );
        }
    }

    #[test]
    fn handle_integrity_error_non_recoverable_messages() {
        let non_recoverable_msgs = [
            "connection refused",
            "timeout",
            "constraint violation",
            "unique constraint failed",
            "no such table",
        ];
        for msg in &non_recoverable_msgs {
            let mut last_recovery: Option<Instant> = None;
            let tmp = tempfile::TempDir::new().unwrap();
            let sqlite_path = tmp.path().join("test.sqlite3");
            let storage_root = tmp.path().join("storage");

            handle_integrity_error("test", msg, &sqlite_path, &storage_root, &mut last_recovery);

            assert!(
                last_recovery.is_none(),
                "'{msg}' should NOT be classified as recoverable"
            );
        }
    }

    #[test]
    fn handle_integrity_error_uses_archive_recovery_when_storage_exists() {
        let mut last_recovery: Option<Instant> = None;
        let tmp = tempfile::TempDir::new().unwrap();
        let sqlite_path = tmp.path().join("test.sqlite3");
        let storage_root = tmp.path().join("storage");

        // Create the storage directory so archive-aware recovery is used.
        std::fs::create_dir_all(&storage_root).unwrap();

        handle_integrity_error(
            "test",
            "database disk image is malformed",
            &sqlite_path,
            &storage_root,
            &mut last_recovery,
        );

        // We can't easily verify which recovery path was used, but
        // the function should not panic when storage_root exists.
        assert!(last_recovery.is_some());
    }

    #[test]
    fn handle_integrity_error_uses_file_recovery_when_no_storage() {
        let mut last_recovery: Option<Instant> = None;
        let tmp = tempfile::TempDir::new().unwrap();
        let sqlite_path = tmp.path().join("test.sqlite3");
        let storage_root = tmp.path().join("nonexistent_storage");

        // storage_root doesn't exist, so file-only recovery is used.
        handle_integrity_error(
            "test",
            "database disk image is malformed",
            &sqlite_path,
            &storage_root,
            &mut last_recovery,
        );

        assert!(last_recovery.is_some());
    }

    #[test]
    fn constants_are_reasonable() {
        const _: () = assert!(
            DEFAULT_QUICK_CHECK_INTERVAL_SECS >= 60,
            "quick check should be at least 1 minute"
        );
        const _: () = assert!(
            MIN_FULL_CHECK_INTERVAL_SECS >= 3600,
            "full check minimum should be at least 1 hour"
        );
        const _: () = assert!(
            RECOVERY_MIN_INTERVAL_SECS >= 10,
            "recovery throttle should be at least 10 seconds"
        );
        const _: () = assert!(
            BACKUP_MAX_AGE_SECS >= 600,
            "backup max age should be at least 10 minutes"
        );
    }

    // ---- bead K4: periodic SQLite maintenance scheduling ----

    #[test]
    fn maintenance_task_due_disabled_when_interval_zero() {
        let now = Instant::now();
        assert!(
            !maintenance_task_due(0, None, now),
            "interval 0 disables the task"
        );
        assert!(!maintenance_task_due(0, Some(now), now));
    }

    #[test]
    fn maintenance_task_due_when_never_run() {
        let now = Instant::now();
        assert!(
            maintenance_task_due(300, None, now),
            "a task that never ran is always due once enabled"
        );
    }

    #[test]
    fn maintenance_task_due_respects_interval() {
        let now = Instant::now();
        let recent = now
            .checked_sub(Duration::from_secs(100))
            .expect("recent instant");
        let stale = now
            .checked_sub(Duration::from_secs(400))
            .expect("stale instant");
        assert!(
            !maintenance_task_due(300, Some(recent), now),
            "100s elapsed < 300s interval: not due"
        );
        assert!(
            maintenance_task_due(300, Some(stale), now),
            "400s elapsed >= 300s interval: due"
        );
        assert!(
            !maintenance_task_due(300, Some(now), now),
            "just ran this instant: not due"
        );
    }

    fn memory_maintenance_pool() -> DbPool {
        let pool_config = DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..DbPoolConfig::default()
        };
        mcp_agent_mail_db::create_pool(&pool_config).expect("create in-memory maintenance pool")
    }

    #[test]
    fn run_db_maintenance_cycle_noop_when_disabled() {
        let config = Config {
            db_maintenance_enabled: false,
            ..Config::default()
        };
        let pool = memory_maintenance_pool();
        let now = Instant::now();
        let sqlite_path = std::path::Path::new("/nonexistent/storage.sqlite3");
        let mut cp = None;
        let mut an = None;
        let mut va = None;
        let mut atc = None;
        let mut dr = None;
        run_db_maintenance_cycle(
            &pool,
            &config,
            sqlite_path,
            now,
            &mut cp,
            &mut an,
            &mut va,
            &mut atc,
            &mut dr,
        );
        assert!(
            cp.is_none() && an.is_none() && va.is_none() && atc.is_none() && dr.is_none(),
            "disabled maintenance must not attempt or advance any task"
        );
    }

    #[test]
    fn scheduled_maintenance_never_vacuums_the_live_mailbox() {
        let directory = tempfile::tempdir().expect("maintenance fixture directory");
        let path = directory.path().join("mailbox.sqlite3");
        let conn = mcp_agent_mail_db::guard_db_conn(
            mcp_agent_mail_db::DbConn::open_file(path.to_string_lossy().as_ref())
                .expect("open runtime maintenance fixture"),
            "close scheduled maintenance fixture",
        );
        conn.execute_raw(
            "PRAGMA journal_mode = DELETE; \
             PRAGMA autocommit_retain = OFF; \
             CREATE TABLE mail(id INTEGER PRIMARY KEY, body TEXT NOT NULL); \
             INSERT INTO mail VALUES (7, 'Preserve this message'); \
             CREATE TABLE discarded(id INTEGER PRIMARY KEY, payload BLOB NOT NULL); \
             WITH RECURSIVE seq(n) AS ( \
                 SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 384 \
             ) INSERT INTO discarded(payload) SELECT zeroblob(2048) FROM seq; \
             DELETE FROM discarded;",
        )
        .expect("seed reclaimable pages without deleting mail");
        let free_pages = || {
            conn.query_sync("PRAGMA freelist_count", &[])
                .expect("read freelist")[0]
                .get_as::<i64>(0)
                .expect("decode freelist")
        };
        let free_before = free_pages();
        assert!(free_before > 0, "fixture must be compactable");
        let bytes_before = std::fs::read(&path).expect("read original mailbox image");
        let pool = DbPool::new(&DbPoolConfig {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&path),
            storage_root: Some(directory.path().join("archive")),
            min_connections: 0,
            max_connections: 2,
            run_migrations: false,
            warmup_connections: 0,
            ..Default::default()
        })
        .expect("create maintenance pool");
        let config = Config {
            db_maintenance_enabled: true,
            db_checkpoint_interval_secs: 0,
            db_analyze_interval_secs: 0,
            db_vacuum_interval_secs: 1,
            db_journal_size_limit_bytes: 0,
            atc_experience_max_rows: 0,
            doctor_retention_enabled: false,
            ..Config::default()
        };
        let now = Instant::now();
        let (mut checkpoint, mut analyze, mut vacuum, mut atc, mut doctor) =
            (None, None, None, None, None);
        run_db_maintenance_cycle(
            &pool,
            &config,
            &path,
            now,
            &mut checkpoint,
            &mut analyze,
            &mut vacuum,
            &mut atc,
            &mut doctor,
        );
        assert_eq!(vacuum, Some(now), "the sidecar cadence was due");
        assert_eq!(free_pages(), free_before, "no automatic mailbox compaction");
        assert_eq!(
            std::fs::read(&path).expect("read mailbox after scheduled maintenance"),
            bytes_before,
            "a due VACUUM interval must leave the mailbox byte-for-byte intact"
        );
        assert_eq!(
            conn.query_sync("SELECT body FROM mail WHERE id = 7", &[])
                .expect("read preserved message")[0]
                .get_as::<String>(0)
                .expect("decode preserved body"),
            "Preserve this message"
        );
        // Positive control: the fixture really would change if the scheduled
        // path accidentally called the primary-mailbox vacuum again.
        pool.vacuum().expect("explicit fixture compaction");
        assert_eq!(free_pages(), 0);
        assert!(std::fs::metadata(&path).unwrap().len() < bytes_before.len() as u64);
    }

    #[test]
    fn age_sweep_uses_sidecar_and_cadence_even_without_row_ceiling() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mailbox.sqlite3");
        let pool = DbPool::new(&DbPoolConfig {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&path),
            storage_root: Some(directory.path().join("archive")),
            min_connections: 0,
            warmup_connections: 0,
            run_migrations: false,
            ..DbPoolConfig::default()
        })
        .unwrap();
        let sidecar = pool.atc_sqlite_path().unwrap();
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(sidecar.as_str()).unwrap();
        asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap()
            .block_on(
                mcp_agent_mail_db::schema::migrate_atc_runtime_canonical_followup(
                    &asupersync::Cx::for_testing(),
                    &conn,
                ),
            )
            .into_result()
            .unwrap();
        conn.execute_raw(
            "INSERT INTO atc_experiences
             (experience_id,decision_id,effect_id,trace_id,claim_id,evidence_id,
              state,subsystem,effect_kind,created_ts)
             VALUES(1,1,1,'t','c','e','open','liveness','probe',1)",
        )
        .unwrap();
        let state = || {
            conn.query_sync("SELECT state FROM atc_experiences", &[])
                .unwrap()[0]
                .get_as::<String>(0)
                .unwrap()
        };
        let mut config = Config {
            db_maintenance_enabled: true,
            db_checkpoint_interval_secs: 0,
            db_analyze_interval_secs: 0,
            db_vacuum_interval_secs: 0,
            db_journal_size_limit_bytes: 0,
            doctor_retention_enabled: false,
            atc_experience_max_rows: 0,
            atc_retention_sweep_interval_secs: 0,
            ..Config::default()
        };
        let now = Instant::now();
        let tick = |config: &Config, last: &mut Option<Instant>| {
            run_db_maintenance_cycle(
                &pool, config, &path, now, &mut None, &mut None, &mut None, last, &mut None,
            );
        };
        let mut last = None;
        tick(&config, &mut last);
        assert_eq!(last, None);
        assert_eq!(state(), "open");
        config.atc_retention_sweep_interval_secs = 60;
        tick(&config, &mut last);
        assert_eq!(last, Some(now));
        assert_eq!(state(), "expired");
        assert!(!path.exists(), "ATC maintenance opened the primary mailbox");
    }

    #[test]
    fn run_db_maintenance_cycle_advances_due_tasks_and_backs_off() {
        let config = Config {
            db_maintenance_enabled: true,
            db_checkpoint_interval_secs: 300,
            db_analyze_interval_secs: 300,
            db_vacuum_interval_secs: 300,
            db_journal_size_limit_bytes: 268_435_456,
            // The doctor recovery-debris sweep is exercised by the
            // recovery_retention unit tests; disable it here so this maintenance
            // test stays hermetic (no filesystem enumeration of the default root).
            doctor_retention_enabled: false,
            ..Config::default()
        };
        let pool = memory_maintenance_pool();
        let now = Instant::now();
        let sqlite_path = std::path::Path::new("/nonexistent/storage.sqlite3");

        // All tasks never-run => all due => cursors advance to `now`. (Ops no-op
        // on a :memory: pool but still record success and advance the cursor.)
        let mut cp = None;
        let mut an = None;
        let mut va = None;
        let mut atc = None;
        let mut dr = None;
        run_db_maintenance_cycle(
            &pool,
            &config,
            sqlite_path,
            now,
            &mut cp,
            &mut an,
            &mut va,
            &mut atc,
            &mut dr,
        );
        assert_eq!(cp, Some(now), "checkpoint cursor advanced");
        assert_eq!(an, Some(now), "analyze cursor advanced");
        assert_eq!(va, Some(now), "vacuum cursor advanced");
        assert_eq!(atc, Some(now), "atc retention cursor advanced");
        assert_eq!(
            dr, None,
            "doctor retention sweep disabled => cursor untouched"
        );

        // Re-running at the same instant: cursors are fresh, so nothing is due
        // and they must stay put (off-hot-path back-off).
        let before = (cp, an, va, atc);
        run_db_maintenance_cycle(
            &pool,
            &config,
            sqlite_path,
            now,
            &mut cp,
            &mut an,
            &mut va,
            &mut atc,
            &mut dr,
        );
        assert_eq!(
            (cp, an, va, atc),
            before,
            "fresh cursors must not re-run within the interval"
        );
    }

    #[cfg(unix)]
    #[test]
    fn gh425_deferred_rotation_uses_short_retry_pacing_and_publishes_after_drain() {
        use mcp_agent_mail_db::snapshot::{record_snapshot_metadata, snapshot_bak_path};

        if !isolated_default_retention_child() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (primary, pool) = retention_mailbox(&root);
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        record_snapshot_metadata(&primary, 2_000_000_000_000_000).unwrap();
        for day in 1..=6 {
            std::fs::copy(
                &primary,
                root.join(format!("mail.sqlite3.bak.200001{day:02}_000000")),
            )
            .unwrap();
        }
        let policy = PeriodicBackupPolicy {
            rotation_budget: Duration::from_secs(3600),
            ..PeriodicBackupPolicy::new(&root, 3)
        };
        let expired = PeriodicBackupPolicy {
            rotation_budget: Duration::ZERO,
            ..policy
        };
        let mut now = Instant::now();
        let mut schedule = AutomaticBackupSchedule::default();

        // Repeated ordinary deferred-rotation passes must stay on short bounded
        // pacing instead of escalating into multi-hour export-failure backoff.
        for _ in 0..5 {
            let wall_now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + schedule::BACKUP_RETENTION_DEFERRED_RETRY.as_secs();
            backup_budget::with_admission(&primary, |admission| {
                let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                    &primary,
                    BackupKind::Proactive,
                    wall_now,
                )
                .unwrap()
                .expect("short deferred pacing must admit the next bounded pass");
                assert!(!lease.retention_repair_spent());
                assert!(run_with_backup_lease(
                    &primary,
                    &mut schedule,
                    || now,
                    Some(expired),
                    admission.unwrap(),
                    lease,
                    |_, _, _| panic!("deferred rotation must not publish or reserve repair"),
                ));
                Ok(())
            })
            .unwrap();
            let finished_wall = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            assert_eq!(schedule.consecutive_failures(), 0);
            assert_eq!(
                schedule.retry_remaining(now),
                schedule::BACKUP_RETENTION_DEFERRED_RETRY
            );
            assert!(
                backup_journal::AutomaticBackupLease::try_begin_at(
                    &primary,
                    BackupKind::Proactive,
                    finished_wall + schedule::BACKUP_RETENTION_DEFERRED_RETRY.as_secs() - 2,
                )
                .unwrap()
                .is_none()
            );
            now += schedule::BACKUP_RETENTION_DEFERRED_RETRY;
        }

        // Once retention has time budget, the very next pass at +60s reclaims
        // the superseded generations and publishes cleanly.
        let published = std::cell::Cell::new(0);
        let ready_wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + schedule::BACKUP_RETENTION_DEFERRED_RETRY.as_secs()
            + 2;
        backup_budget::with_admission(&primary, |admission| {
            let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                &primary,
                BackupKind::Proactive,
                ready_wall,
            )
            .unwrap()
            .expect("retry after short deferred pacing must be admitted");
            assert!(!lease.retention_repair_spent());
            assert!(run_with_backup_lease(
                &primary,
                &mut schedule,
                || now,
                Some(policy),
                admission.unwrap(),
                lease,
                |kind, before_export, admission| {
                    published.set(published.get() + 1);
                    publish_automatic_backup(&pool, policy, kind, before_export, admission)
                },
            ));
            Ok(())
        })
        .unwrap();
        assert_eq!(published.get(), 1);
        assert_eq!(schedule.consecutive_failures(), 0);
        assert_eq!(schedule.retry_remaining(now), Duration::ZERO);
    }

    #[cfg(target_os = "linux")]
    fn commit_retention_messages(primary: &Path) {
        let conn =
            mcp_agent_mail_db::CanonicalDbConn::open_file(primary.to_str().unwrap()).unwrap();
        conn.execute_raw(
            "BEGIN;
             INSERT INTO projects (id, slug, human_key, created_at)
                 VALUES (1, 'retention', '/retention-linux-fixture', 1);
             INSERT INTO agents
                 (id, project_id, name, program, model, task_description,
                  inception_ts, last_active_ts, attachments_policy, contact_policy,
                  reaper_exempt, registration_token)
                 VALUES (1, 1, 'BlueLake', 'test', 'test', '', 1, 1, 'auto', 'auto', 0, NULL);
             INSERT INTO messages
                 (id, project_id, sender_id, subject, body_md, importance,
                  ack_required, created_ts, recipients_json, attachments)
                 VALUES (17, 1, 1, 'first', 'alpha', 'normal', 0, 1, '{}', '[]'),
                        (83, 1, 1, 'last', 'omega', 'normal', 0, 2, '{}', '[]');
             COMMIT;",
        )
        .unwrap();
        conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    fn assert_retention_restore(backup: &Path) {
        use sha2::{Digest as _, Sha256};

        // Restore only the published image, without the pool, WAL or sidecars.
        let restore = backup.with_file_name("restored.sqlite3");
        std::fs::copy(backup, &restore).unwrap();
        let age = backup
            .metadata()
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        let digest = Sha256::digest(std::fs::read(&restore).unwrap());
        let conn =
            mcp_agent_mail_db::CanonicalDbConn::open_file(restore.to_str().unwrap()).unwrap();
        let integrity = conn.query_sync("PRAGMA integrity_check", &[]).unwrap();
        assert_eq!(integrity.len(), 1);
        assert_eq!(integrity[0].get_as::<String>(0).unwrap(), "ok");
        assert!(
            conn.query_sync("PRAGMA foreign_key_check", &[])
                .unwrap()
                .is_empty()
        );
        let messages = conn
            .query_sync("SELECT id, body_md FROM messages ORDER BY id", &[])
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row.get_as::<i64>(0).unwrap(),
                    row.get_as::<String>(1).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            [(17, "alpha".to_owned()), (83, "omega".to_owned())]
        );
        let digest = lower_hex(&digest);
        eprintln!("gh425 restore sha256={digest} age={age:?} integrity=ok ids=[17,83]");
    }

    #[cfg(target_os = "linux")]
    struct RetentionWorkload(std::process::Child);

    #[cfg(target_os = "linux")]
    impl Drop for RetentionWorkload {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(target_os = "linux")]
    impl RetentionWorkload {
        fn start(root: &Path, readers: &[PathBuf]) -> Self {
            use std::process::{Command, Stdio};

            const WORKLOAD: &str = r"
import ctypes, mmap, os, sys, threading
ready_path = sys.argv[1]
paths = sys.argv[2:]
fds = [os.open('/dev/null', os.O_RDONLY | os.O_CLOEXEC) for _ in range(550)]
stop = threading.Event()
count = 2 if paths else 256
barrier = threading.Barrier(count)
threads = []
if paths:
    # Only a worker retains the even-indexed images. In the leader, close
    # each original and reuse its descriptor number for an unrelated inode.
    private = threading.Event()
    held = [os.open(path, os.O_RDONLY) for path in paths[::2]]
    def worker():
        libc = ctypes.CDLL(None, use_errno=True)
        if libc.unshare(0x400) != 0:
            os._exit(1)
        private.set()
        barrier.wait()
        stop.wait()
        for fd in held:
            if os.pread(fd, 6, 0) != b'SQLite':
                os._exit(2)
    t = threading.Thread(target=worker, daemon=True)
    t.start()
    threads.append(t)
    assert private.wait(10)
    for fd in held:
        os.dup2(fds[0], fd)
    # Map the odd-indexed images after unshare, then close every descriptor,
    # including any duplicate that Python's mmap implementation created.
    mappings = []
    for path in paths[1::2]:
        with open(path, 'rb') as fh:
            mappings.append(mmap.mmap(fh.fileno(), 0, access=mmap.ACCESS_READ))
    for entry in os.listdir('/proc/thread-self/fd'):
        fd = int(entry)
        try:
            target = os.readlink('/proc/thread-self/fd/' + entry)
        except FileNotFoundError:
            continue
        if target in paths[1::2]:
            os.close(fd)
for _ in range(count - 1 - len(threads)):
    t = threading.Thread(target=lambda: (barrier.wait(), stop.wait()), daemon=True)
    t.start()
    threads.append(t)
barrier.wait()
assert len(os.listdir('/proc/self/task')) == count
assert len(os.listdir('/proc/self/fd')) >= 550
with open(ready_path + '.tmp', 'w', encoding='utf-8') as out:
    out.write('ready\n')
os.replace(ready_path + '.tmp', ready_path)
assert sys.stdin.readline().strip() == 'release'
if paths:
    assert all(mapping[:6] == b'SQLite' for mapping in mappings)
stop.set()
for t in threads:
    t.join()
for fd in fds:
    os.close(fd)
";
            let ready = root.join("gh425-workload-ready");
            // ubs:ignore -- Fixed test-only Python workload; paths passed via argv.
            let mut workload = Self(
                Command::new("python3")
                    .args(["-u", "-c", WORKLOAD])
                    .arg(&ready)
                    .args(readers)
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let deadline = Instant::now() + Duration::from_secs(15);
            while !ready.exists() {
                assert_eq!(workload.0.try_wait().unwrap(), None, "workload failed");
                assert!(Instant::now() < deadline, "workload readiness timed out");
                std::thread::sleep(Duration::from_millis(20));
            }
            workload
        }

        fn release(mut self) {
            use std::io::Write as _;
            writeln!(self.0.stdin.take().unwrap(), "release").unwrap();
            let status = self.0.wait().unwrap();
            assert!(status.success(), "workload exited with {status}");
        }
    }

    #[cfg(target_os = "linux")]
    fn retry_retention_after_release(
        pool: &DbPool,
        policy: PeriodicBackupPolicy<'_>,
        schedule: &mut AutomaticBackupSchedule,
        mut now: Instant,
    ) {
        let primary = Path::new(pool.sqlite_path());
        let failures = schedule.consecutive_failures();
        let delay = match failures {
            0 => schedule::BACKUP_RETENTION_DEFERRED_RETRY,
            1 => schedule::BACKUP_RETRY_INITIAL,
            _ => panic!("unexpected failure debt after one reader refusal"),
        };
        for pass in 1..=8 {
            // Advance only the scheduler and journal clocks. Each pass still
            // has the production rotation deadline, real scans and real I/O.
            assert_eq!(schedule.retry_remaining(now), delay);
            let just_before = now + delay.saturating_sub(Duration::from_secs(1));
            now += delay;
            assert_eq!(schedule.next_attempt(just_before), None);
            assert_eq!(schedule.next_attempt(now), Some(BackupKind::Verified));
            let due = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + delay.as_secs();
            eprintln!(
                "gh425 retry pass={pass} wall={due} delay={delay:?} failures={failures} budget={:?}",
                policy.rotation_budget
            );
            let mut published = false;
            backup_budget::with_admission(primary, |admission| {
                let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                    primary,
                    BackupKind::Verified,
                    due,
                )
                .unwrap()
                .expect("durable backoff should admit the scheduled retry");
                assert!(lease.retention_repair_spent());
                assert!(run_with_backup_lease(
                    primary,
                    schedule,
                    || now,
                    Some(policy),
                    admission.unwrap(),
                    lease,
                    |kind, before_export, admission| {
                        assert_eq!(kind, BackupKind::Verified);
                        let result =
                            publish_automatic_backup(pool, policy, kind, before_export, admission);
                        published = matches!(result, Ok(true));
                        result
                    },
                ));
                Ok(())
            })
            .unwrap();
            if published {
                assert_eq!(schedule.consecutive_failures(), 0);
                assert_eq!(schedule.retry_remaining(now), Duration::ZERO);
                return;
            }
            assert_eq!(schedule.consecutive_failures(), failures);
        }
        panic!("released readers still blocked publication after eight scheduled retries");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gh425_full_retention_waits_for_private_and_mapped_readers_then_resumes() {
        use mcp_agent_mail_db::snapshot::{snapshot_bak_path, snapshot_meta_path};
        use sha2::{Digest as _, Sha256};

        if !isolated_default_retention_child() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (primary, pool) = retention_mailbox(&root);
        let policy = PeriodicBackupPolicy::new(&root, 3);
        let held = (1..=8)
            .map(|day| {
                let path = root.join(format!("mail.sqlite3.bak.200001{day:02}_000000"));
                std::fs::copy(&primary, &path).unwrap();
                path
            })
            .collect::<Vec<_>>();
        let hash = |path: &Path| Sha256::digest(std::fs::read(path).unwrap());
        let seed = hash(&primary);
        let workload = RetentionWorkload::start(&root, &held);
        let mut schedule = AutomaticBackupSchedule::default();
        // A saturated mailbox without a verified pin is allowed one repair.
        // Spend it through the real exporter before testing refusal.
        assert!(run_automatic_backup(&pool, &root, &mut schedule));
        assert_eq!(schedule.consecutive_failures(), 0);
        let backup = snapshot_bak_path(&primary);
        let metadata = snapshot_meta_path(&primary);
        let prior = (hash(&backup), hash(&metadata));
        commit_retention_messages(&primary);
        schedule.request_verified();

        // Classify both reader types independently of the background deadline.
        let report = crate::backup_rotation::rotate_storage_backups(&root, &primary, 3).unwrap();
        assert_eq!(report.deleted, 0, "{report:?}");
        for (index, reason) in [(0, "active file reader"), (1, "active memory mapping")] {
            assert!(
                report.failures.iter().any(|failure| {
                    failure.source == held[index] && failure.error.contains(reason)
                }),
                "{report:?}"
            );
        }
        let error = crate::backup_rotation::admit_periodic_publication(&root, &primary, 3)
            .expect_err("reader-held backups still occupy the periodic budget");
        assert!(crate::backup_rotation::periodic_publication_budget_exhausted(&error));
        let now = Instant::now();
        assert!(run_admitted_backup_with(
            &primary,
            &mut schedule,
            || now,
            Some(policy),
            |_, _, _| panic!("a second over-budget export must not start"),
        ));
        assert_eq!((hash(&backup), hash(&metadata)), prior);
        for path in &held {
            assert_eq!(hash(path), seed);
        }
        let seed = lower_hex(&seed);
        eprintln!(
            "gh425 held sha256={seed} readers=private-fd,mmap refusals={} retry={:?}",
            report.failures.len(),
            schedule.retry_remaining(now)
        );
        workload.release();
        retry_retention_after_release(&pool, policy, &mut schedule, now);
        assert_retention_restore(&backup);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gh425_large_shared_table_workload_still_reclaims_and_publishes_automatic_backup() {
        use mcp_agent_mail_db::snapshot::{record_snapshot_metadata, snapshot_bak_path};

        if !isolated_default_retention_child() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (primary, pool) = retention_mailbox(&root);
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        record_snapshot_metadata(&primary, 2_000_000_000_000_000).unwrap();
        for day in 1..=6 {
            std::fs::copy(
                &primary,
                root.join(format!("mail.sqlite3.bak.200001{day:02}_000000")),
            )
            .unwrap();
        }
        let budget_err = crate::backup_rotation::admit_periodic_publication(&root, &primary, 3)
            .expect_err("fixture must start over periodic publication budget");
        assert!(crate::backup_rotation::periodic_publication_budget_exhausted(&budget_err));
        commit_retention_messages(&primary);
        let workload = RetentionWorkload::start(&root, &[]);

        let policy = PeriodicBackupPolicy {
            rotation_budget: Duration::from_secs(20),
            ..PeriodicBackupPolicy::new(&root, 3)
        };
        let mut now = Instant::now();
        let mut schedule = AutomaticBackupSchedule::default();
        let produced = std::cell::Cell::new(0);
        for pass in 0..8 {
            let wall_now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + pass * (schedule::BACKUP_RETENTION_DEFERRED_RETRY.as_secs() + 2);
            backup_budget::with_admission(&primary, |admission| {
                let lease = backup_journal::AutomaticBackupLease::try_begin_at(
                    &primary,
                    BackupKind::Proactive,
                    wall_now,
                )
                .unwrap()
                .expect("short deferred pacing must admit bounded reclamation retries");
                assert!(!lease.retention_repair_spent());
                assert!(run_with_backup_lease(
                    &primary,
                    &mut schedule,
                    || now,
                    Some(policy),
                    admission.unwrap(),
                    lease,
                    |kind, before_export, admission| {
                        let res =
                            publish_automatic_backup(&pool, policy, kind, before_export, admission);
                        if matches!(res, Ok(true)) {
                            produced.set(produced.get() + 1);
                        }
                        res
                    },
                ));
                Ok(())
            })
            .unwrap();
            eprintln!(
                "gh425 shared tasks=256 fds=550 pass={pass} wall={wall_now} budget={:?} published={} retry={:?}",
                policy.rotation_budget,
                produced.get(),
                schedule.retry_remaining(now)
            );
            assert_eq!(schedule.consecutive_failures(), 0);
            if produced.get() == 1 {
                break;
            }
            assert_eq!(
                schedule.retry_remaining(now),
                schedule::BACKUP_RETENTION_DEFERRED_RETRY
            );
            now += schedule::BACKUP_RETENTION_DEFERRED_RETRY;
        }
        workload.release();
        assert_eq!(
            produced.get(),
            1,
            "automatic backup must reclaim and publish even with a 256-thread x 550-FD host process"
        );
        assert_eq!(schedule.consecutive_failures(), 0);
        assert_eq!(
            crate::backup_rotation::inspect_storage_backups(&primary)
                .unwrap()
                .artifact_count,
            3
        );
        assert_retention_restore(&backup);
    }
}
