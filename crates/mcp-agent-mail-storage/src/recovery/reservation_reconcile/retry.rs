//! Retained, source-revalidated retries for terminal reservation publication.
//!
//! Scan positions may pass a busy archive only while its ID remains in this
//! bounded queue. Conflicting evidence is never retried as a lock failure.
//! Nothing here retains an artifact payload or authorizes an active lease.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use super::*;
use crate::recovery::message_reconcile::database::durability::releases;

mod checkpoint;

const MAX_RETRY_IDS: usize = 1024;
const RETRY_IDS_PER_BATCH: usize = 8;
const RETRY_REPAIRS_PER_BATCH: usize = 2;
const RETRY_ADMISSIONS_PER_BATCH: usize = 2;
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const PRIORITY_ROWS_PER_PAGE: usize = 128;
/// Rest earned per unit of history round, about 1.5% of a core at the
/// worker's 20% duty target.
const HISTORY_REST_FACTOR: u32 = 12;
/// Rests shorter than the worker's idle minute would change nothing.
const MIN_HISTORY_REST: Duration = Duration::from_secs(60);
const MAX_HISTORY_REST: Duration = Duration::from_secs(6 * 60 * 60);

/// Pause between whole-history rounds, proportional to how long one takes.
///
/// A round re-verifies every terminal release ever recorded. Restarting it a
/// minute after it ends keeps a large, idle mailbox at the full duty cap
/// forever (br-bzzj0). Only this lane rests: retained retries and unexpired
/// leases, which still block other agents, keep their own cadence. The state
/// is process-local, so a restart always begins with a fresh round.
///
/// Rounds over the agent roster rest in the same way.
#[derive(Debug, Default)]
pub(in crate::recovery) struct HistoryPace {
    /// Absent between rounds, and for a round resumed from a checkpoint whose
    /// real duration this process did not observe.
    round: Option<HistoryRound>,
    unresolved: usize,
    rest_until: Option<Instant>,
}

#[derive(Debug)]
struct HistoryRound {
    started: Instant,
    deferred: usize,
}

impl HistoryPace {
    pub(in crate::recovery) fn resting(&self, now: Instant) -> bool {
        self.rest_until.is_some_and(|until| now < until)
    }

    pub(in crate::recovery) const fn begin(&mut self, now: Instant) {
        self.rest_until = None;
        self.round = Some(HistoryRound {
            started: now,
            deferred: 0,
        });
    }

    pub(in crate::recovery) const fn record_deferred(&mut self, deferred: usize) {
        if let Some(round) = &mut self.round {
            round.deferred += deferred;
        }
    }

    /// Newly unresolved evidence earns one prompt second look. The same
    /// conflicts found again wait for an operator and must not hot-scan.
    pub(in crate::recovery) fn finish(&mut self, now: Instant) {
        let Some(round) = self.round.take() else {
            return;
        };
        let previous = std::mem::replace(&mut self.unresolved, round.deferred);
        if round.deferred != previous {
            return;
        }
        let rest = now
            .saturating_duration_since(round.started)
            .saturating_mul(HISTORY_REST_FACTOR)
            .min(MAX_HISTORY_REST);
        if rest >= MIN_HISTORY_REST {
            self.rest_until = Some(now + rest);
        }
    }
}

#[derive(Debug)]
struct DeferredRelease {
    id: i64,
    attempts: u32,
    ready_at: Instant,
}

#[derive(Debug, Default)]
pub(super) struct RetryQueue {
    pending: VecDeque<DeferredRelease>,
    // The publication fence is process-local. Only the IDs and scan positions
    // need to survive a restart, never an observation of a previous holder.
    fence_blocked: bool,
    checkpoint: checkpoint::State,
}

impl RetryQueue {
    pub(super) fn next_ready_at(&self) -> Option<Instant> {
        self.pending.iter().map(|retry| retry.ready_at).min()
    }

    fn contains(&self, id: i64) -> bool {
        self.pending.iter().any(|retry| retry.id == id)
    }

    pub(super) fn is_full(&self) -> bool {
        self.pending.len() >= MAX_RETRY_IDS
    }

    fn forget(&mut self, id: i64) {
        self.pending.retain(|retry| retry.id != id);
    }

    fn defer(&mut self, id: i64, now: Instant) -> bool {
        let previous = self.pending.iter().position(|retry| retry.id == id);
        if previous.is_none() && self.is_full() {
            return false;
        }
        let attempts = previous
            .and_then(|index| self.pending.remove(index))
            .map_or(0, |retry| retry.attempts.saturating_add(1));
        let backoff = if attempts == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs(1_u64 << attempts.saturating_sub(1).min(6)).min(MAX_BACKOFF)
        };
        self.pending.push_back(DeferredRelease {
            id,
            attempts,
            ready_at: now + backoff,
        });
        true
    }

    fn due(&self, now: Instant) -> Vec<i64> {
        self.pending
            .iter()
            .filter(|retry| retry.ready_at <= now)
            .take(RETRY_IDS_PER_BATCH)
            .map(|retry| retry.id)
            .collect()
    }
}

pub(super) fn transient(error: &StorageError) -> bool {
    use std::io::ErrorKind;

    // A failed write/fsync under resource pressure is not contrary release
    // evidence. Retain only its ID: the next pass must reread the live source
    // and revalidate every archive target, including partially written work.
    // Git reference contention and allocation failures can occur after the
    // working file changed but before its release reached HEAD. Their typed
    // errors retain the same bounded debt; neither proves that the native
    // publication fence is busy or grants authority over conflicting bytes.
    // Do not classify by error text, broaden ordinary permission/path
    // failures, or turn cancellation into another scheduled publication.
    matches!(
        error,
        StorageError::LockContention { .. }
            | StorageError::LockTimeout(_)
            | StorageError::GitIndexLock { .. }
    ) || matches!(error, StorageError::Git(error)
        if error.code() == git2::ErrorCode::Locked
            || error.class() == git2::ErrorClass::NoMemory)
        || matches!(error, StorageError::Io(error)
        if matches!(error.kind(),
            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ResourceBusy
                | ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::OutOfMemory)
            || crate::recovery::is_file_descriptor_exhaustion(error))
}

fn finish(
    mut report: ReservationReconcileReport,
    queue: &RetryQueue,
) -> ReservationReconcileReport {
    report.retry_len = queue.pending.len();
    report
}

fn advance(position: &mut ScanPosition, id: i64) {
    position.after = id;
    if position.ceiling == Some(id) {
        position.ceiling = None;
    }
}

/// Only temporary admission pressure may yield a successful partial report.
/// A changed or untrusted source must still abort the pass.
#[derive(Debug, thiserror::Error)]
enum PassFailure {
    #[error("reservation reconciliation deferred: recovery promotion or admission contention")]
    Busy,
    #[error("{0}")]
    Source(String),
}

impl From<PassFailure> for String {
    fn from(error: PassFailure) -> Self {
        error.to_string()
    }
}

/// Hold promotion exclusion only for one source observation/publication.
/// A pass may be resumed after a promotion starts, so each scope must refuse
/// a retired or rebound pool before observing another numeric reservation ID.
fn admit_source(
    pool: &DbPool,
    config: &Config,
    expected_identity: Option<&str>,
) -> Result<mcp_agent_mail_db::write_barrier::WriteActivityGuard, PassFailure> {
    let activity =
        mcp_agent_mail_db::write_barrier::try_begin_write_activity().ok_or(PassFailure::Busy)?;
    if pool.is_closed()
        || expected_identity.is_some_and(|expected| pool.sqlite_identity_key() != expected)
    {
        return Err(PassFailure::Source(
            "reservation reconciliation source changed; rescan required".into(),
        ));
    }
    validate_source(pool, config).map_err(PassFailure::Source)?;
    if corruption_circuit_breaker().is_tripped() {
        return Err(PassFailure::Source(
            "reservation reconciliation refused: corruption breaker open".into(),
        ));
    }
    Ok(activity)
}

struct PassControl<'a> {
    identity: &'a str,
    // The checkpointed maintenance path binds its logical generation too.
    // Some(None) is an admitted legacy source without a generation row;
    // None preserves the ordinary in-memory API's per-release source proof.
    generation: Option<Option<&'a str>>,
    stop: &'a AtomicBool,
    verification: &'a mut PassVerification,
    retry_admissions: usize,
}

// History already walks a bounded primary-key page. Priority must bound its
// metadata walk, too: a primary-key scan for live leases can examine every
// expired reservation in a healthy mailbox. Name the expiry index so the cost
// follows unexpired leases, not mailbox age, and one page normally suffices.
fn select_ids(
    cx: &Cx,
    pool: &DbPool,
    position: &mut ScanPosition,
    limit: i64,
    priority: bool,
) -> Result<Vec<i64>, String> {
    if !priority {
        return super::select_ids(cx, pool, position, limit, false);
    }
    let limit = usize::try_from(limit)
        .ok()
        .filter(|limit| *limit > 0 && *limit <= PRIORITY_ROWS_PER_PAGE)
        .ok_or("invalid reservation priority candidate budget")?;
    let mut selected = ScanPosition {
        after: position.after,
        ceiling: position.ceiling,
    };
    let ids = read_discovery(cx, pool, |conn| {
        require_writable(conn)?;
        if selected.ceiling.is_none() {
            let rows = discovery_query(
                conn,
                "SELECT COALESCE(MAX(id), 0) FROM file_reservations",
                &[],
            )?;
            selected.ceiling = Some(
                rows.first()
                    .ok_or("reservation ID aggregate is missing")?
                    .get_as::<i64>(0)
                    .map_err(source_error)?,
            );
            selected.after = 0;
        }
        let ceiling = selected.ceiling.unwrap_or(0);
        // Release evidence is a projection, not a WHERE predicate. One SQL
        // snapshot supplies the bounded IDs and both hot-row/ledger evidence.
        // No unbounded path/reason strings are materialized during discovery.
        let sql = format!(
            "SELECT fr.id, CASE WHEN fr.released_ts IS NOT NULL OR EXISTS \
          (SELECT 1 FROM file_reservation_releases rr WHERE rr.reservation_id = fr.id) \
         THEN 1 ELSE 0 END AS eligible \
         FROM file_reservations fr INDEXED BY idx_file_reservations_expires_ts \
         WHERE fr.expires_ts > ?3 AND fr.id > ?1 AND fr.id <= ?2 \
         ORDER BY fr.id LIMIT {PRIORITY_ROWS_PER_PAGE}"
        );
        let rows = discovery_query(
            conn,
            &sql,
            &[
                selected.after.into(),
                ceiling.into(),
                mcp_agent_mail_db::now_micros().into(),
            ],
        )?;
        if rows.is_empty() {
            selected.ceiling = None;
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        let mut last = selected.after;
        for row in &rows {
            let id = row.get_named::<i64>("id").map_err(source_error)?;
            let eligible = row.get_named::<i64>("eligible").map_err(source_error)?;
            if id <= last || id > ceiling || !matches!(eligible, 0 | 1) {
                return Err("reservation priority page contains invalid selection evidence".into());
            }
            last = id;
            if eligible == 1 && ids.len() < limit {
                ids.push(id);
            }
        }
        // An entirely nonmatching page has no publication/retry debt to retain.
        // Otherwise leave advancement to the existing per-ID execution loop:
        // even a two-write budget break cannot consume the unprocessed page tail.
        if ids.is_empty() && !cx.checkpoint().is_err() {
            advance(&mut selected, last);
        }
        Ok(ids)
    })?;
    *position = selected;
    Ok(ids)
}

/// Return false on cancellation, without consuming the candidate or its debt.
fn attempt(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    control: &mut PassControl<'_>,
    id: i64,
    queue: &mut RetryQueue,
    report: &mut ReservationReconcileReport,
) -> Result<bool, PassFailure> {
    let activity = admit_source(pool, config, Some(control.identity))?;
    let mut attempted = false;
    let mut archive_state = ReservationArchiveState::default();
    // Failed checkout/query operations retain retry debt. Validated malformed
    // identity or missing holder evidence still remains a conflict; neither
    // outcome can authorize publication without a fresh live source read.
    let (source, result) = match read_source(cx, pool, id) {
        Ok(Some(source)) => {
            if control
                .generation
                .is_some_and(|expected| source.generation.as_deref() != expected)
            {
                // This ID belonged to a different pass binding. Refuse the
                // whole pass without consuming its scan position or retry.
                drop(activity);
                log_release_decision(
                    &source,
                    &archive_state,
                    &Err(ReleaseFailure::from(
                        "reservation reconciliation source generation changed; rescan required",
                    )),
                );
                return Err(PassFailure::Source(
                    "reservation reconciliation source generation changed; rescan required".into(),
                ));
            }
            // Capture the failure sequence before publication. A later WBQ
            // failure requires another complete proof even for identical bytes.
            let tickets = releases::tickets_for(config, &source.project_slug, &source.artifact);
            let admission = if control.generation.is_some() && queue.contains(id) {
                control.retry_admissions += 1;
                ReleaseAdmission::RetainedRetry(control.stop)
            } else {
                ReleaseAdmission::Immediate
            };
            let result = publish_release(
                cx,
                pool,
                config,
                &source,
                ReleaseTargets::WithOwnedAliases,
                admission,
                &mut attempted,
                &mut archive_state,
                control.verification,
            );
            if result.is_ok() {
                // Publication guards have unwound; retain the source lease
                // until fresh source and complete canonical/alias proof ends.
                durability::confirm_repaired(
                    cx,
                    pool,
                    config,
                    control.identity,
                    &source,
                    &tickets,
                    control.stop,
                );
            }
            (Some(source), result)
        }
        Ok(None) => (None, Ok(false)),
        Err(error) => (None, Err(error)),
    };
    // The source connection and all archive guards have already returned.
    // Neither diagnostics nor another item may prolong this exclusion.
    drop(activity);
    #[cfg(test)]
    {
        tests::observe_boundary(tests::Boundary::Verification {
            discoveries: control.verification.discoveries,
            project_decodes: control.verification.project_decodes,
            directory_reads: control.verification.directories.reads(),
        });
        tests::observe_boundary(tests::Boundary::Attempt(id));
    }
    if let Some(source) = &source {
        log_release_decision(source, &archive_state, &result);
    } else {
        super::super::log_reservation_source_decision(
            id,
            if result.is_err() {
                "unavailable"
            } else {
                "not_terminal"
            },
            "verify_terminal_release",
            &result,
        );
    }
    report.attempted += usize::from(attempted);
    if control.stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
        report.interrupted = true;
        return Ok(false);
    }
    // Only a terminal source reached publish_release. Active rows also
    // return Ok(false), but their scan says nothing about fence availability.
    if source.is_some() && matches!(&result, Ok(false)) {
        report.verified_releases += 1;
    }
    Ok(record_result(id, result, queue, report, Instant::now()))
}

/// Record one completed source/publication outcome, after cancellation has
/// been checked. False leaves the scan candidate unconsumed if its retry
/// cannot be retained. This seam never creates artifacts or grants authority.
fn record_result(
    id: i64,
    result: Result<bool, ReleaseFailure>,
    queue: &mut RetryQueue,
    report: &mut ReservationReconcileReport,
    now: Instant,
) -> bool {
    report.scanned += 1;
    match result {
        Ok(repaired) => {
            if repaired {
                report.repaired += 1;
            } else {
                report.unchanged += 1;
            }
            queue.forget(id);
        }
        Err(error) => {
            report.deferred += 1;
            let retryable = error.transient;
            if retryable {
                report.deferred_transient += 1;
                if !queue.defer(id, now) {
                    // The caller reserves capacity before attempting a fresh
                    // ID. Keep this defensive path no-loss if that changes.
                    report.budget_exhausted = true;
                    return false;
                }
                if error.publication_fence_busy {
                    queue.fence_blocked = true;
                    report.publication_fence_busy = true;
                    tracing::debug!(target: "maintenance", event = "reservation_release_reconcile_fence_busy",
                        reservation_id = id, reason = %error, retry_len = queue.pending.len(),
                        "retained release and paused reconciliation at the shared publication fence");
                    return true;
                }
            } else {
                queue.forget(id);
            }
            tracing::warn!(target: "maintenance", event = "reservation_release_reconcile_deferred",
                reservation_id = id, reason = %error, transient = retryable,
                "reservation source and conflicting archive evidence retained");
        }
    }
    true
}

pub(super) fn run(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    cursor: &mut ReservationReconcileCursor,
    stop: &AtomicBool,
) -> Result<ReservationReconcileReport, String> {
    let mut report = ReservationReconcileReport::default();
    if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
        report.interrupted = true;
        return Ok(finish(report, &cursor.retries));
    }
    // Retry work precedes ordinary selection, so it must independently pass
    // the same writable-source admission before touching any archive path.
    {
        let _admission = admit_source(pool, config, None)?;
        read_discovery(cx, pool, require_writable)?;
        let identity = pool.sqlite_identity_key();
        if identity != cursor.source_identity {
            // Pool turnover alone must not release checkpoint ownership or
            // discard unsaved retry debt. An empty key is explicit source
            // invalidation, while unknown/changed bindings still require the
            // ordinary reset before any retained ID can be attempted.
            if !cursor.source_identity.is_empty()
                && cursor
                    .retries
                    .checkpoint
                    .matches_live_source(cx, pool, config)?
            {
                cursor.source_identity = identity;
            } else {
                let checkpoint_enabled = cursor.retries.checkpoint.enabled;
                *cursor = ReservationReconcileCursor {
                    source_identity: identity,
                    ..Default::default()
                };
                cursor.retries.checkpoint.enabled = checkpoint_enabled;
            }
        }
    }
    // Checkpoint staging, decision logging and the gaps between items retain
    // no database activity. Every later source scope is independently admitted.
    checkpoint::run(cx, pool, config, cursor, stop)
}

/// Admission may close between successfully completed items. Preserve that
/// progress for the maintenance observer, including its last-repair health
/// timestamp, while yielding the unconsumed work to a later bounded pass.
fn refused_pass(
    error: PassFailure,
    mut report: ReservationReconcileReport,
    queue: &RetryQueue,
    discovery_progress: bool,
) -> Result<ReservationReconcileReport, String> {
    if matches!(error, PassFailure::Busy)
        && (discovery_progress || report.scanned > 0 || report.attempted > 0)
    {
        report.budget_exhausted = true;
        Ok(finish(report, queue))
    } else {
        Err(error.into())
    }
}

fn run_batch(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    cursor: &mut ReservationReconcileCursor,
    stop: &AtomicBool,
    expected_generation: Option<Option<&str>>,
) -> Result<ReservationReconcileReport, String> {
    let mut report = ReservationReconcileReport::default();
    let mut release_turn = None;
    if cursor.retries.fence_blocked {
        // GH#428: one stalled publisher blocks *all* releases. Do not rotate
        // through the FIFO or discover more debt while it still owns the
        // fence. Request a bounded cooperative opening so back-to-back native
        // publishers cannot starve this probe. It grants no authority, holds
        // no source lease/connection, and stamps no mutation epoch; publication
        // still acquires the real guard and revalidates the live source.
        if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
            report.interrupted = true;
            return Ok(finish(report, &cursor.retries));
        }
        // The checkpointed worker owns no DB lease or reader here. Ask
        // back-to-back publishers for an opening instead of sampling a
        // saturated fence once per minute. One-shot callers never wait.
        let available = if expected_generation.is_some()
            && cursor
                .next_retry_at()
                .is_some_and(|at| at <= Instant::now())
        {
            release_turn = repair_lock::wait_for_release_turn(|| {
                report.interrupted = stop.load(Ordering::Acquire) || cx.checkpoint().is_err();
                report.interrupted
            });
            release_turn.is_some()
        } else {
            crate::publication_fence_available_for_repair_turn()
        };
        if !available {
            report.publication_fence_busy = !report.interrupted;
            return Ok(finish(report, &cursor.retries));
        }
        cursor.retries.fence_blocked = false;
        #[cfg(test)]
        tests::observe_boundary(tests::Boundary::FenceReady);
    }
    if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
        report.interrupted = true;
        return Ok(finish(report, &cursor.retries));
    }
    // Checkpoint restoration and busy-fence deferral precede injection. A
    // retained ID keeps its FIFO position and cooldown; ledger recovery never
    // consumes capacity twice or grants authority to a captured release.
    let now = Instant::now();
    releases::seed_retries(config, expected_generation.flatten(), |id| {
        if cursor.retries.contains(id) || cursor.retries.is_full() {
            return false;
        }
        cursor.retries.defer(id, now)
    });
    let source_identity = cursor.source_identity.clone();
    let mut verification = PassVerification::for_batch();
    let mut control = PassControl {
        identity: &source_identity,
        generation: expected_generation,
        stop,
        verification: &mut verification,
        retry_admissions: 0,
    };
    let due = cursor.retries.due(Instant::now());
    let mut selected_count = i64::try_from(due.len()).expect("bounded retry selection");
    let mut seen = HashSet::new();
    let mut discovery_progress = false;
    let mut history_rested = false;
    for id in due {
        if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
            report.interrupted = true;
            return Ok(finish(report, &cursor.retries));
        }
        // A busy fence refuses before a write is attempted. Bound admission
        // waits independently, so contention cannot spend eight 50 ms waits
        // in one pass or consume the fresh-discovery lanes' publication slots.
        if report.attempted >= RETRY_REPAIRS_PER_BATCH
            || control.retry_admissions >= RETRY_ADMISSIONS_PER_BATCH
        {
            report.budget_exhausted = true;
            break;
        }
        if corruption_circuit_breaker().is_tripped() {
            return Err("reservation reconciliation stopped: source corruption observed".into());
        }
        let result = attempt(
            cx,
            pool,
            config,
            &mut control,
            id,
            &mut cursor.retries,
            &mut report,
        );
        drop(release_turn.take());
        match result {
            Ok(true) => {}
            Ok(false) => return Ok(finish(report, &cursor.retries)),
            Err(error) => {
                return refused_pass(error, report, &cursor.retries, discovery_progress);
            }
        }
        if report.publication_fence_busy {
            return Ok(finish(report, &cursor.retries));
        }
        seen.insert(id);
    }
    // Preserve both new guard-unblocking work and historical progress even
    // under permanent retry pressure: at least one write slot for each lane.
    let priority_limit =
        (report.attempted + PRIORITY_REPAIRS_PER_BATCH).min(MAX_REPAIRS_PER_BATCH - 1);
    for unexpired_only in [true, false] {
        let position = if unexpired_only {
            &mut cursor.priority
        } else {
            &mut cursor.history
        };
        let remaining = IDS_PER_BATCH - selected_count;
        let id_limit = if unexpired_only {
            PRIORITY_IDS_PER_BATCH.min(remaining)
        } else {
            remaining
        };
        if id_limit == 0 {
            break;
        }
        if !unexpired_only && position.ceiling.is_none() {
            let now = Instant::now();
            if cursor.pace.resting(now) {
                history_rested = true;
                break;
            }
            cursor.pace.begin(now);
        }
        let deferred_before = report.deferred;
        let repair_limit = if unexpired_only {
            priority_limit
        } else {
            MAX_REPAIRS_PER_BATCH
        };
        let before_selection = (position.after, position.ceiling);
        let ids = match admit_source(pool, config, Some(&source_identity)) {
            Ok(_selection) => select_ids(cx, pool, position, id_limit, unexpired_only)?,
            Err(error) => {
                return refused_pass(error, report, &cursor.retries, discovery_progress);
            }
        };
        discovery_progress |= before_selection != (position.after, position.ceiling);
        report.scan_advanced |= before_selection != (position.after, position.ceiling);
        #[cfg(test)]
        tests::observe_boundary(tests::Boundary::Selection(unexpired_only));
        selected_count += i64::try_from(ids.len()).expect("bounded selection");
        for id in ids {
            if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
                report.interrupted = true;
                return Ok(finish(report, &cursor.retries));
            }
            // The retained lane owns its cooldown and turn. Scan duplicates
            // may advance because their debt remains recorded, never evicted.
            if seen.contains(&id) || cursor.retries.contains(id) {
                advance(position, id);
                discovery_progress = true;
                report.scan_advanced = true;
                continue;
            }
            if report.attempted >= repair_limit || cursor.retries.is_full() {
                report.budget_exhausted = true;
                break;
            }
            if corruption_circuit_breaker().is_tripped() {
                return Err(
                    "reservation reconciliation stopped: source corruption observed".into(),
                );
            }
            match attempt(
                cx,
                pool,
                config,
                &mut control,
                id,
                &mut cursor.retries,
                &mut report,
            ) {
                Ok(true) => {}
                Ok(false) => return Ok(finish(report, &cursor.retries)),
                Err(error) => {
                    return refused_pass(error, report, &cursor.retries, discovery_progress);
                }
            }
            seen.insert(id);
            advance(position, id);
            report.scan_advanced = true;
            if report.publication_fence_busy {
                return Ok(finish(report, &cursor.retries));
            }
        }
        if !unexpired_only {
            cursor
                .pace
                .record_deferred(report.deferred - deferred_before);
            if position.ceiling.is_none() {
                cursor.pace.finish(Instant::now());
            }
        }
    }
    // Consuming a healthy page is discovery progress, not proof that the
    // mailbox is settled. A lost release can lie behind thousands of already
    // archived or still-active rows. Continue this finite history round at
    // catch-up cadence instead of sleeping a minute after each unchanged page.
    // History covers every reservation. Priority can finish on a different
    // pass; waiting for both cursors to finish together can keep restarting
    // one round while the other ends, hot-scanning a fully healthy mailbox.
    // Conflicts do not accelerate discovery, and history completion returns
    // to idle unless actual publication limits or retry debt require more work.
    // While history rests, an unfinished priority round must drive itself: it
    // cannot restart history, so this ends with that round.
    let unfinished = if history_rested {
        cursor.priority.ceiling.is_some()
    } else {
        cursor.history.ceiling.is_some()
    };
    if report.deferred == 0 && (report.scanned > 0 || report.scan_advanced) && unfinished {
        report.budget_exhausted = true;
    }
    Ok(finish(report, &cursor.retries))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Boundary {
        FenceReady,
        Selection(bool),
        Attempt(i64),
        Verification {
            discoveries: usize,
            project_decodes: usize,
            directory_reads: usize,
        },
    }

    type BoundaryObserver = Box<dyn FnMut(Boundary)>;

    std::thread_local! {
        static BOUNDARY_OBSERVER: std::cell::RefCell<Option<BoundaryObserver>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn observe_boundary(boundary: Boundary) {
        BOUNDARY_OBSERVER.with(|slot| {
            if let Some(observer) = slot.borrow_mut().as_mut() {
                observer(boundary);
            }
        });
    }

    struct ObserveBoundary;

    impl ObserveBoundary {
        fn new(observer: impl FnMut(Boundary) + 'static) -> Self {
            BOUNDARY_OBSERVER.with(|slot| {
                assert!(slot.borrow().is_none());
                *slot.borrow_mut() = Some(Box::new(observer));
            });
            Self
        }
    }

    impl Drop for ObserveBoundary {
        fn drop(&mut self) {
            BOUNDARY_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }

    fn seed_healthy_releases(cx: &Cx, pool: &DbPool, config: &Config, count: i64) -> Vec<PathBuf> {
        assert!((2..=IDS_PER_BATCH).contains(&count));
        let conn = outcome(block_on(pool.acquire(cx))).unwrap();
        for id in 402..401 + count {
            conn.execute_raw(&format!(
                "INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id},71,81,'file-{id}.rs',1,'terminal',1000000,9000000,5000000)"
            )).unwrap();
        }
        drop(conn);
        let archive = crate::ensure_archive(config, "project").unwrap();
        let project = archive.root.join("project.json");
        fs::write(&project, br#"{"slug":"project","human_key":"/project"}"#).unwrap();
        let mut relative = vec!["projects/project/project.json".to_string()];
        let mut paths = Vec::new();
        for id in 401..401 + count {
            let source = read_source(cx, pool, id).unwrap().unwrap();
            let path = archive
                .root
                .join("file_reservations")
                .join(reservation_artifact_filename(
                    source.generation.as_deref(),
                    id,
                ));
            crate::ensure_parent_dir(&path).unwrap();
            fs::write(&path, serde_json::to_vec_pretty(&source.artifact).unwrap()).unwrap();
            relative.push(crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap());
            paths.push(path);
        }
        crate::commit_paths_with_retry(
            &archive.repo_root,
            config,
            "test: healthy reservation history",
            &relative.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .unwrap();
        paths
    }

    #[test]
    fn gh428_verifying_a_current_release_counts_before_the_next_fence_refusal() {
        super::super::tests::fixture(|cx, pool, config| {
            seed_healthy_releases(cx, pool, config, 2);
            // Close the fence after 401 has returned its guard, before 402.
            let mut owner = None;
            let observer = ObserveBoundary::new(move |boundary| {
                if boundary == Boundary::Attempt(401) {
                    assert!(owner.is_none());
                    owner = crate::FenceLease::try_acquire();
                    assert!(owner.is_some());
                }
            });
            let mut cursor = ReservationReconcileCursor::default();
            let report = run(cx, pool, config, &mut cursor, &AtomicBool::new(false)).unwrap();
            drop(observer);
            assert!(report.publication_fence_busy);
            assert_eq!(
                (report.scanned, report.unchanged, report.verified_releases),
                (2, 1, 1)
            );
            assert_eq!((report.attempted, report.repaired), (0, 0));
            assert_eq!((report.deferred_transient, report.retry_len), (1, 1));
            assert!(cursor.retries.contains(402));
            assert!(!cursor.retries.contains(401));
        });
    }

    #[test]
    fn cancelled_verification_does_not_count_as_completed_progress() {
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            seed_healthy_releases(cx, pool, config, 2);
            let stop = Rc::new(AtomicBool::new(false));
            let cancel = Rc::clone(&stop);
            let observer = ObserveBoundary::new(move |boundary| {
                if boundary == Boundary::Attempt(401) {
                    cancel.store(true, Ordering::Release);
                }
            });
            let mut cursor = ReservationReconcileCursor::default();
            let report = run(cx, pool, config, &mut cursor, &stop).unwrap();
            drop(observer);
            assert!(report.interrupted);
            assert_eq!(
                (report.scanned, report.unchanged, report.verified_releases),
                (0, 0, 0)
            );
            assert_eq!(cursor.history.after, 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn healthy_batch_reads_repository_project_and_directories_once() {
        use std::cell::RefCell;
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            let paths = seed_healthy_releases(cx, pool, config, IDS_PER_BATCH);
            let before = paths
                .iter()
                .map(fs::read)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let head = Repository::open(&config.storage_root)
                .unwrap()
                .head()
                .unwrap()
                .target();
            let observations = Rc::new(RefCell::new(Vec::new()));
            let observed = Rc::clone(&observations);
            let observer = ObserveBoundary::new(move |boundary| {
                if let Boundary::Verification {
                    discoveries,
                    project_decodes,
                    directory_reads,
                } = boundary
                {
                    observed
                        .borrow_mut()
                        .push((discoveries, project_decodes, directory_reads));
                }
            });
            // Independent passes cannot inherit discovery or identity proof,
            // even when they revisit the same healthy history immediately.
            for _ in 0..2 {
                let report = run(
                    cx,
                    pool,
                    config,
                    &mut ReservationReconcileCursor::default(),
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!(report.scanned, usize::try_from(IDS_PER_BATCH).unwrap());
                assert_eq!(report.unchanged, report.scanned);
                assert_eq!(
                    (report.attempted, report.repaired, report.deferred),
                    (0, 0, 0)
                );
            }
            drop(observer);
            assert_eq!(
                observations.borrow().len(),
                usize::try_from(2 * IDS_PER_BATCH).unwrap()
            );
            // Root, `projects`, the project and its reservations.
            assert!(
                observations
                    .borrow()
                    .iter()
                    .all(|entry| *entry == (1, 1, 4))
            );
            assert_eq!(
                paths
                    .iter()
                    .map(fs::read)
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap(),
                before
            );
            assert_eq!(
                Repository::open(&config.storage_root)
                    .unwrap()
                    .head()
                    .unwrap()
                    .target(),
                head
            );
        });
    }

    fn project_change_between_rows_is_freshly_verified(committed_only: bool) {
        use std::cell::Cell;
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            let paths = seed_healthy_releases(cx, pool, config, 2);
            let second_before = fs::read(&paths[1]).unwrap();
            let project = config.storage_root.join("projects/project/project.json");
            let original = fs::read(&project).unwrap();
            let changed = br#"{"slug":"project","human_key":"/foreign"}"#;
            let observed = Rc::new(Cell::new(false));
            let visited = Rc::clone(&observed);
            let mutation_config = config.clone();
            let mutation_project = project.clone();
            let original_for_mutation = original.clone();
            let observer = ObserveBoundary::new(move |boundary| {
                if boundary != Boundary::Attempt(401) || visited.replace(true) {
                    return;
                }
                let modified = fs::metadata(&mutation_project).unwrap().modified().unwrap();
                fs::write(&mutation_project, changed).unwrap();
                if committed_only {
                    crate::commit_paths_with_retry(
                        &mutation_config.storage_root,
                        &mutation_config,
                        "test: changed committed project identity",
                        &["projects/project/project.json"],
                    )
                    .unwrap();
                    fs::write(&mutation_project, &original_for_mutation).unwrap();
                } else {
                    // Identical length and mtime cannot stand in for the
                    // fresh working-byte comparison under project ownership.
                    fs::File::options()
                        .write(true)
                        .open(&mutation_project)
                        .unwrap()
                        .set_times(fs::FileTimes::new().set_modified(modified))
                        .unwrap();
                }
            });
            let report = run(
                cx,
                pool,
                config,
                &mut ReservationReconcileCursor::default(),
                &AtomicBool::new(false),
            )
            .unwrap();
            drop(observer);
            assert!(observed.get());
            assert_eq!(
                (report.scanned, report.unchanged, report.deferred),
                (2, 1, 1)
            );
            assert_eq!((report.attempted, report.repaired), (0, 0));
            assert_eq!(fs::read(&paths[1]).unwrap(), second_before);
            assert_eq!(
                fs::read(project).unwrap(),
                if committed_only {
                    original
                } else {
                    changed.to_vec()
                }
            );
        });
    }

    #[test]
    fn pass_rechecks_changed_working_project_bytes_between_rows() {
        project_change_between_rows_is_freshly_verified(false);
    }

    #[test]
    fn pass_rechecks_new_head_project_identity_between_rows() {
        project_change_between_rows_is_freshly_verified(true);
    }

    #[test]
    fn pass_rechecks_changed_repository_configuration_between_rows() {
        use std::cell::Cell;
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            let paths = seed_healthy_releases(cx, pool, config, 2);
            let second_before = fs::read(&paths[1]).unwrap();
            let config_path = config.storage_root.join(".git/config");
            let original = fs::read(&config_path).unwrap();
            let mut changed = original.clone();
            changed.extend_from_slice(b"\n[unfinished-section\n");
            let observed = Rc::new(Cell::new(false));
            let visited = Rc::clone(&observed);
            let mutation_path = config_path.clone();
            let observer = ObserveBoundary::new(move |boundary| {
                if boundary == Boundary::Attempt(401) && !visited.replace(true) {
                    fs::write(&mutation_path, &changed).unwrap();
                }
            });
            let result = run(
                cx,
                pool,
                config,
                &mut ReservationReconcileCursor::default(),
                &AtomicBool::new(false),
            );
            drop(observer);
            assert!(observed.get());
            // Establish that actual Git discovery rejects the changed config,
            // rather than asserting only a cache counter.
            let discovery_failed = Repository::open(&config.storage_root).is_err();
            fs::write(config_path, original).unwrap();
            assert!(discovery_failed);
            let report = result.unwrap();
            assert_eq!(
                (report.scanned, report.unchanged, report.deferred),
                (2, 1, 1)
            );
            assert_eq!((report.attempted, report.repaired), (0, 0));
            assert_eq!(fs::read(&paths[1]).unwrap(), second_before);
        });
    }

    #[test]
    fn pass_rechecks_packed_reference_bytes_with_preserved_mtime() {
        use std::cell::Cell;
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            let paths = seed_healthy_releases(cx, pool, config, 2);
            let second_before = fs::read(&paths[1]).unwrap();
            let repository = Repository::open(&config.storage_root).unwrap();
            let head = repository.head().unwrap();
            let healthy = head.target().unwrap();
            let branch = head.name().unwrap().to_string();
            drop(head);
            let project = config.storage_root.join("projects/project/project.json");
            let original = fs::read(&project).unwrap();
            fs::write(&project, br#"{"slug":"project","human_key":"/foreign"}"#).unwrap();
            crate::commit_paths_with_retry(
                &config.storage_root,
                config,
                "test: packed reference changes project identity",
                &["projects/project/project.json"],
            )
            .unwrap();
            let conflicting = repository.head().unwrap().target().unwrap();
            assert_ne!(healthy, conflicting);
            fs::write(&project, original).unwrap();
            let packed = repository.path().join("packed-refs");
            let healthy_refs = format!("# pack-refs with: peeled\n{healthy} {branch}\n");
            let conflicting_refs = format!("# pack-refs with: peeled\n{conflicting} {branch}\n");
            assert_eq!(healthy_refs.len(), conflicting_refs.len());
            fs::write(&packed, healthy_refs).unwrap();
            // Preserve the loose reference as evidence while making the real
            // repository resolve HEAD through its packed reference file.
            fs::rename(
                repository.path().join(&branch),
                repository.path().join("held-loose-head"),
            )
            .unwrap();
            assert_eq!(
                Repository::open(&config.storage_root)
                    .unwrap()
                    .head()
                    .unwrap()
                    .target(),
                Some(healthy)
            );
            let modified = fs::metadata(&packed).unwrap().modified().unwrap();
            let observed = Rc::new(Cell::new(false));
            let visited = Rc::clone(&observed);
            let observer = ObserveBoundary::new(move |boundary| {
                if boundary == Boundary::Attempt(401) && !visited.replace(true) {
                    fs::write(&packed, &conflicting_refs).unwrap();
                    fs::File::options()
                        .write(true)
                        .open(&packed)
                        .unwrap()
                        .set_times(fs::FileTimes::new().set_modified(modified))
                        .unwrap();
                }
            });
            let report = run(
                cx,
                pool,
                config,
                &mut ReservationReconcileCursor::default(),
                &AtomicBool::new(false),
            )
            .unwrap();
            drop(observer);
            assert!(observed.get());
            assert_eq!(
                Repository::open(&config.storage_root)
                    .unwrap()
                    .head()
                    .unwrap()
                    .target(),
                Some(conflicting)
            );
            assert_eq!(
                (report.scanned, report.unchanged, report.deferred),
                (2, 1, 1)
            );
            assert_eq!((report.attempted, report.repaired), (0, 0));
            assert_eq!(fs::read(&paths[1]).unwrap(), second_before);
        });
    }

    #[test]
    fn pass_refuses_missing_objects_before_unborn_head_publication() {
        use std::cell::Cell;
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            let paths = seed_healthy_releases(cx, pool, config, 2);
            let second_before = fs::read(&paths[1]).unwrap();
            let repository = Repository::open(&config.storage_root).unwrap();
            let branch = repository.head().unwrap().name().unwrap().to_string();
            let objects = repository.path().join("objects");
            let held = repository.path().join("held-objects-directory");
            let observed = Rc::new(Cell::new(false));
            let visited = Rc::clone(&observed);
            let mutation_root = config.storage_root.clone();
            let mutation_objects = objects.clone();
            let mutation_held = held.clone();
            let observer = ObserveBoundary::new(move |boundary| {
                if boundary == Boundary::Attempt(401) && !visited.replace(true) {
                    Repository::open(&mutation_root)
                        .unwrap()
                        .set_head("refs/heads/missing-objects-test")
                        .unwrap();
                    fs::rename(&mutation_objects, &mutation_held).unwrap();
                }
            });
            let result = run(
                cx,
                pool,
                config,
                &mut ReservationReconcileCursor::default(),
                &AtomicBool::new(false),
            );
            drop(observer);
            assert!(observed.get());
            let untouched = !objects.exists();
            fs::rename(held, objects).unwrap();
            Repository::open(&config.storage_root)
                .unwrap()
                .set_head(&branch)
                .unwrap();
            let report = result.unwrap();
            assert_eq!(
                (report.scanned, report.unchanged, report.deferred),
                (2, 1, 1)
            );
            assert_eq!((report.attempted, report.repaired), (0, 0));
            assert!(untouched, "refused publication recreated object storage");
            assert_eq!(fs::read(&paths[1]).unwrap(), second_before);
        });
    }

    #[test]
    fn pass_does_not_hide_a_removed_project_blob_in_the_object_cache() {
        use std::cell::Cell;
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            let paths = seed_healthy_releases(cx, pool, config, 2);
            let second_before = fs::read(&paths[1]).unwrap();
            let repository = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repository).unwrap().unwrap();
            let oid = tree
                .get_path(Path::new("projects/project/project.json"))
                .unwrap()
                .id()
                .to_string();
            let object = repository
                .path()
                .join("objects")
                .join(&oid[..2])
                .join(&oid[2..]);
            let held = repository.path().join("held-project-object");
            assert!(
                object.is_file(),
                "fixture must exercise a real loose Git object"
            );
            let observed = Rc::new(Cell::new(false));
            let visited = Rc::clone(&observed);
            let moved_object = object.clone();
            let moved_held = held.clone();
            let observer = ObserveBoundary::new(move |boundary| {
                if boundary == Boundary::Attempt(401) && !visited.replace(true) {
                    fs::rename(&moved_object, &moved_held).unwrap();
                }
            });
            let result = run(
                cx,
                pool,
                config,
                &mut ReservationReconcileCursor::default(),
                &AtomicBool::new(false),
            );
            drop(observer);
            assert!(observed.get());
            fs::rename(held, object).unwrap();
            let report = result.unwrap();
            assert_eq!(
                (report.scanned, report.unchanged, report.deferred),
                (2, 1, 1)
            );
            assert_eq!((report.attempted, report.repaired), (0, 0));
            assert_eq!(fs::read(&paths[1]).unwrap(), second_before);
        });
    }

    #[test]
    fn pass_rediscovers_a_replaced_git_directory_between_rows() {
        use std::cell::Cell;
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            let paths = seed_healthy_releases(cx, pool, config, 2);
            let second_before = fs::read(&paths[1]).unwrap();
            let observed = Rc::new(Cell::new(false));
            let visited = Rc::clone(&observed);
            let root = config.storage_root.clone();
            let observer = ObserveBoundary::new(move |boundary| {
                if boundary == Boundary::Attempt(401) && !visited.replace(true) {
                    fs::rename(root.join(".git"), root.join("held-git-directory")).unwrap();
                    Repository::init(&root).unwrap();
                }
            });
            let report = run(
                cx,
                pool,
                config,
                &mut ReservationReconcileCursor::default(),
                &AtomicBool::new(false),
            )
            .unwrap();
            drop(observer);
            assert!(observed.get());
            assert_eq!(
                (report.scanned, report.unchanged, report.deferred),
                (2, 1, 0)
            );
            assert_eq!((report.attempted, report.repaired), (1, 1));
            assert_eq!(fs::read(&paths[1]).unwrap(), second_before);
            let repository = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repository).unwrap().unwrap();
            let entry = tree
                .get_path(Path::new(
                    "projects/project/file_reservations/id-402-gaabb.json",
                ))
                .unwrap();
            assert_eq!(
                repository.find_blob(entry.id()).unwrap().content(),
                second_before
            );
            // The former repository cannot supply a false "already committed"
            // result for the replacement repository's initially unborn HEAD.
            assert!(config.storage_root.join("held-git-directory").is_dir());
        });
    }

    fn exercise_promotion_between_items(boundary: Boundary) {
        use mcp_agent_mail_db::write_barrier::{
            active_writer_count, try_acquire_promotion_barrier_if_idle,
        };
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES(402, 71, 81, 'another/*.rs', 1, 'another terminal release', 1000000, 9000000, 6000000)").unwrap();
            drop(conn);
            let visited = Rc::new(Cell::new(false));
            let observed_writers = Rc::new(Cell::new(usize::MAX));
            let source_available = Rc::new(Cell::new(false));
            let held = Rc::new(RefCell::new(None));
            let observer_visited = Rc::clone(&visited);
            let observer_writers = Rc::clone(&observed_writers);
            let observer_available = Rc::clone(&source_available);
            let observer_held = Rc::clone(&held);
            let observer_pool = pool.clone();
            let observer_cx = cx.clone();
            let observer = ObserveBoundary::new(move |stage| {
                if stage != boundary || observer_visited.replace(true) {
                    return;
                }
                observer_writers.set(active_writer_count());
                *observer_held.borrow_mut() = try_acquire_promotion_barrier_if_idle();
                // A real checkout from this capacity-one pool establishes
                // that selection/publication also returned its source reader.
                observer_available
                    .set(outcome(block_on(observer_pool.acquire(&observer_cx))).is_ok());
            });
            let mut cursor = ReservationReconcileCursor::default();
            let stop = AtomicBool::new(false);
            let result = run(cx, pool, config, &mut cursor, &stop);
            let promotion_admitted = held.borrow().is_some();
            let after = cursor.history.after;
            let first = config
                .storage_root
                .join("projects/project/file_reservations/id-401-gaabb.json");
            let second = config
                .storage_root
                .join("projects/project/file_reservations/id-402-gaabb.json");
            let first_published = first.exists();
            let second_published = second.exists();
            drop(observer);
            drop(held.borrow_mut().take());

            assert!(visited.get());
            assert_eq!(observed_writers.get(), 0);
            assert!(source_available.get());
            assert!(promotion_admitted, "the pass retained promotion exclusion");
            let partial = result.unwrap();
            let completed = usize::from(boundary == Boundary::Attempt(401));
            assert_eq!(
                (partial.scanned, partial.attempted, partial.repaired),
                (completed, completed, completed),
                "admission closure lost completed progress from maintenance reporting"
            );
            assert_eq!((partial.deferred, partial.retry_len), (0, 0));
            assert!(partial.budget_exhausted);
            assert!(!partial.interrupted);
            assert_eq!(
                after,
                if boundary == Boundary::Attempt(401) {
                    401
                } else {
                    0
                }
            );
            assert_eq!(first_published, boundary == Boundary::Attempt(401));
            assert!(!second_published, "closed admission consumed the next ID");
            assert_eq!(active_writer_count(), 0);

            let resumed = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(resumed.deferred, 0);
            assert_eq!(resumed.retry_len, 0);
            for id in [401, 402] {
                let relative = format!("projects/project/file_reservations/id-{id}-gaabb.json");
                let bytes = fs::read(config.storage_root.join(&relative)).unwrap();
                let value: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(value["db_generation"], "aabb");
                assert!(timestamp(&value["released_ts"]).unwrap() > 0);
                let repo = Repository::open(&config.storage_root).unwrap();
                let tree = repo.head().unwrap().peel_to_tree().unwrap();
                let entry = tree.get_path(Path::new(&relative)).unwrap();
                assert_eq!(repo.find_blob(entry.id()).unwrap().content(), bytes);
            }
        });
    }

    #[test]
    fn promotion_can_begin_after_selection_without_consuming_the_page() {
        exercise_promotion_between_items(Boundary::Selection(false));
    }

    #[test]
    fn promotion_can_begin_between_terminal_releases_and_later_work_resumes() {
        exercise_promotion_between_items(Boundary::Attempt(401));
    }

    #[test]
    fn changed_pass_generation_does_not_consume_the_next_retained_release() {
        use mcp_agent_mail_db::write_barrier::try_acquire_promotion_barrier_if_idle;
        use std::cell::Cell;
        use std::rc::Rc;

        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES(402, 71, 81, 'another/*.rs', 1, 'another terminal release', 1000000, 9000000, 6000000)").unwrap();
            drop(conn);
            let now = Instant::now();
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ..Default::default()
            };
            assert!(cursor.retries.defer(401, now));
            assert!(cursor.retries.defer(402, now));
            let visited = Rc::new(Cell::new(false));
            let observer_visited = Rc::clone(&visited);
            let observer_pool = pool.clone();
            let observer_cx = cx.clone();
            let observer = ObserveBoundary::new(move |stage| {
                if stage != Boundary::Attempt(401) || observer_visited.replace(true) {
                    return;
                }
                let _promotion = try_acquire_promotion_barrier_if_idle()
                    .expect("completed first release returned source authority");
                let conn = outcome(block_on(observer_pool.acquire(&observer_cx))).unwrap();
                conn.execute_raw("UPDATE db_identity SET generation_id='ccdd' WHERE singleton=0")
                    .unwrap();
            });
            let result = cursor.reconcile_checkpointed(cx, pool, config, &AtomicBool::new(false));
            drop(observer);
            assert!(visited.get());
            assert!(result.unwrap_err().contains("source generation changed"));
            assert_eq!(cursor.retries.pending.len(), 1);
            let retained = cursor.retries.pending.front().unwrap();
            assert_eq!(
                (retained.id, retained.attempts, retained.ready_at),
                (402, 0, now)
            );
            assert_eq!(cursor.history.after, 0);
            assert!(
                config
                    .storage_root
                    .join("projects/project/file_reservations/id-401-gaabb.json")
                    .is_file()
            );
            for generation in ["aabb", "ccdd"] {
                assert!(
                    !config
                        .storage_root
                        .join(format!(
                            "projects/project/file_reservations/id-402-g{generation}.json"
                        ))
                        .exists(),
                    "an old pass must not authorize its next numeric ID in another generation"
                );
            }
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    #[test]
    fn resource_pressure_is_retryable_without_trusting_error_text() {
        use std::io::{Error, ErrorKind};

        #[cfg(any(unix, windows))]
        for error in crate::recovery::descriptor_exhaustion_errors() {
            assert!(transient(&error.into()));
        }
        for kind in [
            ErrorKind::WouldBlock,
            ErrorKind::TimedOut,
            ErrorKind::ResourceBusy,
            ErrorKind::StorageFull,
            ErrorKind::QuotaExceeded,
            ErrorKind::OutOfMemory,
        ] {
            assert!(
                transient(&Error::new(kind, "opaque I/O failure").into()),
                "{kind:?}"
            );
        }
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidData,
            ErrorKind::NotFound,
            ErrorKind::AlreadyExists,
            ErrorKind::Interrupted,
            ErrorKind::Other,
        ] {
            assert!(
                !transient(&Error::new(kind, "disk full; quota exceeded; resource busy").into()),
                "error text must not promote {kind:?} into retry authority"
            );
        }
        assert!(!transient(&invalid("disk full; foreign generation")));
        assert!(!transient(&StorageError::Git(git2::Error::from_str(
            "disk full"
        ))));
    }

    #[test]
    fn git_lock_and_allocation_errors_retain_debt_without_claiming_fence_contention() {
        for (code, class) in [
            (git2::ErrorCode::Locked, git2::ErrorClass::Reference),
            (git2::ErrorCode::Locked, git2::ErrorClass::Os),
            (git2::ErrorCode::GenericError, git2::ErrorClass::NoMemory),
        ] {
            let error = StorageError::Git(git2::Error::new(code, class, "opaque Git failure"));
            let failure = ReleaseFailure::from(error);
            assert!(failure.transient, "{code:?}/{class:?}");
            assert!(!failure.publication_fence_busy);
            let now = Instant::now();
            let mut queue = RetryQueue::default();
            let mut report = ReservationReconcileReport::default();
            assert!(record_result(
                401,
                Err(failure),
                &mut queue,
                &mut report,
                now
            ));
            assert_eq!((report.deferred, report.deferred_transient), (1, 1));
            assert_eq!(queue.due(now), [401]);
            assert!(!report.publication_fence_busy);
            assert!(!queue.fence_blocked);
        }
        // Neither a repository error class nor a message mentioning locks or
        // memory proves transient contention. Preserve ordinary refusals.
        for (code, class) in [
            (git2::ErrorCode::GenericError, git2::ErrorClass::Os),
            (git2::ErrorCode::GenericError, git2::ErrorClass::Reference),
            (git2::ErrorCode::NotFound, git2::ErrorClass::Odb),
            (git2::ErrorCode::Modified, git2::ErrorClass::Reference),
        ] {
            assert!(!transient(&StorageError::Git(git2::Error::new(
                code,
                class,
                "reference locked; out of memory",
            ))));
        }
    }

    #[test]
    fn pressure_results_retain_ids_and_rotate_with_bounded_backoff() {
        use std::io::{Error, ErrorKind};

        let now = Instant::now();
        let mut queue = RetryQueue::default();
        for (index, kind) in [
            ErrorKind::ResourceBusy,
            ErrorKind::StorageFull,
            ErrorKind::QuotaExceeded,
            ErrorKind::OutOfMemory,
        ]
        .into_iter()
        .enumerate()
        {
            let id = 401 + i64::try_from(index).unwrap();
            let mut report = ReservationReconcileReport {
                attempted: 1,
                ..Default::default()
            };
            assert!(record_result(
                id,
                Err(Error::from(kind).into()),
                &mut queue,
                &mut report,
                now
            ));
            let report = finish(report, &queue);
            assert_eq!(
                (report.scanned, report.deferred, report.deferred_transient),
                (1, 1, 1)
            );
            assert_eq!(
                (report.attempted, report.repaired, report.unchanged),
                (1, 0, 0)
            );
            assert_eq!(report.retry_len, index + 1);
            assert!(!report.budget_exhausted);
            assert!(!report.interrupted);
        }
        assert_eq!(queue.due(now), [401, 402, 403, 404]);
        for _ in 0..100 {
            let mut report = ReservationReconcileReport::default();
            assert!(record_result(
                401,
                Err(Error::from(ErrorKind::StorageFull).into()),
                &mut queue,
                &mut report,
                now
            ));
        }
        assert_eq!(queue.pending.len(), 4);
        assert_eq!(queue.due(now), [402, 403, 404]);
        assert_eq!(queue.pending.back().unwrap().id, 401);
        assert_eq!(queue.pending.back().unwrap().ready_at, now + MAX_BACKOFF);
        let mut report = ReservationReconcileReport::default();
        assert!(record_result(
            401,
            Ok(true),
            &mut queue,
            &mut report,
            now + MAX_BACKOFF
        ));
        assert_eq!(
            (report.scanned, report.repaired, report.deferred),
            (1, 1, 0)
        );
        assert!(!queue.contains(401));
        assert_eq!(queue.pending.len(), 3);
    }

    #[test]
    fn unretained_pressure_result_does_not_consume_a_full_queue_candidate() {
        let now = Instant::now();
        let mut queue = RetryQueue::default();
        for id in 1..=i64::try_from(MAX_RETRY_IDS).unwrap() {
            assert!(queue.defer(id, now));
        }
        let mut report = ReservationReconcileReport::default();
        assert!(!record_result(
            50_000,
            Err(std::io::Error::from(std::io::ErrorKind::QuotaExceeded).into()),
            &mut queue,
            &mut report,
            now,
        ));
        assert!(report.budget_exhausted);
        assert_eq!(report.deferred_transient, 1);
        assert_eq!(queue.pending.len(), MAX_RETRY_IDS);
        assert_eq!(queue.pending.front().unwrap().id, 1);
        assert_eq!(
            queue.pending.back().unwrap().id,
            i64::try_from(MAX_RETRY_IDS).unwrap()
        );
        assert!(!queue.contains(50_000));
    }

    #[test]
    fn conflicting_result_withdraws_only_its_own_retry() {
        let now = Instant::now();
        let mut queue = RetryQueue::default();
        assert!(queue.defer(401, now));
        assert!(queue.defer(402, now));
        let mut report = ReservationReconcileReport::default();
        assert!(record_result(
            401,
            Err(invalid("resource busy; foreign generation").into()),
            &mut queue,
            &mut report,
            now
        ));
        assert_eq!(
            (report.deferred, report.deferred_transient, report.repaired),
            (1, 0, 0)
        );
        assert!(!queue.contains(401));
        assert!(queue.contains(402));
    }

    fn source_outage_retains_release_before_history_wrap(during_publication: bool) {
        super::super::tests::fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, before) = super::super::tests::seed_artifact(config, &source, "aabb", false);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..482 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'source-retry/{id}.rs', 1, 'active', 1000000, 9000000, NULL)")).unwrap();
            }
            // Temporarily make the real SQL source unavailable without
            // fabricating a storage outcome or touching any archive evidence.
            // The connection-local flag is a witness that the failed reader
            // is detached instead of being returned to this one-slot pool.
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            conn.execute_raw("ALTER TABLE agents RENAME TO release_source_agents_held")
                .unwrap();
            conn.execute_raw("COMMIT").unwrap();
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            drop(conn);
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                history: ScanPosition {
                    after: 432,
                    ceiling: Some(481),
                },
                ..Default::default()
            };
            let mut failed = ReservationReconcileReport::default();
            if during_publication {
                let mut attempted = false;
                let result = publish_release(
                    cx,
                    pool,
                    config,
                    &source,
                    ReleaseTargets::WithOwnedAliases,
                    ReleaseAdmission::Immediate,
                    &mut attempted,
                    &mut ReservationArchiveState::default(),
                    &mut PassVerification::default(),
                );
                assert!(
                    !attempted,
                    "failed source recheck cannot authorize publication"
                );
                assert!(record_result(
                    401,
                    result,
                    &mut cursor.retries,
                    &mut failed,
                    Instant::now()
                ));
            } else {
                assert!(
                    attempt(
                        cx,
                        pool,
                        config,
                        &mut PassControl {
                            identity: &pool.sqlite_identity_key(),
                            generation: None,
                            retry_admissions: 0,
                            stop: &AtomicBool::new(false),
                            verification: &mut PassVerification::default(),
                        },
                        401,
                        &mut cursor.retries,
                        &mut failed,
                    )
                    .unwrap()
                );
            }
            assert_eq!(
                (failed.scanned, failed.deferred, failed.deferred_transient),
                (1, 1, 1)
            );
            assert_eq!((failed.attempted, failed.repaired), (0, 0));
            assert_eq!(cursor.retries.due(Instant::now()), [401]);
            assert_eq!(fs::read(&path).unwrap(), before);

            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                0,
                "a source retry must not reuse the reader whose query failed"
            );
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            conn.execute_raw("ALTER TABLE release_source_agents_held RENAME TO agents")
                .unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET reason='current source after recovery' WHERE id=401",
            )
            .unwrap();
            conn.execute_raw("COMMIT").unwrap();
            drop(conn);
            let resumed = run(cx, pool, config, &mut cursor, &AtomicBool::new(false)).unwrap();
            assert_eq!(
                (resumed.repaired, resumed.retry_len, resumed.deferred),
                (1, 0, 0)
            );
            assert!(cursor.history.after > 432 && cursor.history.after < 481);
            assert!(resumed.scanned <= usize::try_from(IDS_PER_BATCH).unwrap());
            assert!(resumed.attempted <= MAX_REPAIRS_PER_BATCH);
            let artifact = read_artifact(&path).unwrap().unwrap();
            assert_eq!(artifact.value["reason"], "current source after recovery");
            assert_eq!(artifact.value["operator_note"], "preserve this note");
            assert_eq!(
                artifact.value["released_ts"],
                source.artifact["released_ts"]
            );
            let repo = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            assert_eq!(
                committed_artifact(
                    &repo,
                    Some(&tree),
                    "projects/project/file_reservations/id-401-gaabb.json"
                )
                .unwrap()
                .unwrap()
                .bytes,
                artifact.bytes
            );
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("SELECT COUNT(*) FROM file_reservations", &[])
                    .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                81
            );
            assert_eq!(
                conn.query_sync(
                    "SELECT released_ts FROM file_reservation_releases WHERE reservation_id=401",
                    &[]
                )
                .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                5_000_000
            );
        });
    }

    #[test]
    fn unavailable_release_source_is_retained_and_repairs_before_history_wrap() {
        source_outage_retains_release_before_history_wrap(false);
    }

    #[test]
    fn unavailable_publication_source_is_retained_and_releases_its_failed_reader() {
        source_outage_retains_release_before_history_wrap(true);
    }

    #[test]
    fn invalid_release_identity_is_not_a_source_outage_or_a_failed_reader() {
        super::super::tests::fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, before) = super::super::tests::seed_artifact(config, &source, "aabb", false);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE db_identity SET generation_id='not-a-generation' WHERE singleton=0",
            )
            .unwrap();
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            drop(conn);
            let mut queue = RetryQueue::default();
            assert!(queue.defer(401, Instant::now()));
            assert!(queue.defer(402, Instant::now()));
            let mut report = ReservationReconcileReport::default();
            assert!(
                attempt(
                    cx,
                    pool,
                    config,
                    &mut PassControl {
                        identity: &pool.sqlite_identity_key(),
                        generation: None,
                        retry_admissions: 0,
                        stop: &AtomicBool::new(false),
                        verification: &mut PassVerification::default(),
                    },
                    401,
                    &mut queue,
                    &mut report,
                )
                .unwrap()
            );
            assert_eq!(
                (report.deferred, report.deferred_transient, report.attempted),
                (1, 0, 0)
            );
            assert_eq!(queue.due(Instant::now()), [402]);
            assert_eq!(fs::read(path).unwrap(), before);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                1,
                "valid SQL returning conflicting data must keep its healthy reader"
            );
            conn.execute_raw("PRAGMA query_only = OFF").unwrap();
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_enospc_outcome_replays_live_release_before_history_wrap() {
        use std::io::Write;

        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..482 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'pressure/{id}.rs', 1, 'active', 1000000, 9000000, NULL)")).unwrap();
            }
            drop(conn);
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, before) = super::super::tests::seed_artifact(config, &source, "aabb", false);
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                history: ScanPosition {
                    after: 432,
                    ceiling: Some(481),
                },
                ..Default::default()
            };
            // Exercise a genuine kernel ENOSPC at the outcome-recording seam.
            // This is not a claim that the archive filesystem itself was full.
            // The resumed pass below uses the real source and Git publisher.
            let error = std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap()
                .write_all(b"release witness")
                .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(nix::libc::ENOSPC));
            assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
            let mut failed = ReservationReconcileReport::default();
            assert!(record_result(
                401,
                Err(error.into()),
                &mut cursor.retries,
                &mut failed,
                Instant::now()
            ));
            assert_eq!((failed.deferred, failed.deferred_transient), (1, 1));
            assert_eq!(cursor.retries.due(Instant::now()), [401]);
            assert_eq!(fs::read(&path).unwrap(), before);

            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET reason='after disk recovery' WHERE id=401",
            )
            .unwrap();
            drop(conn);
            let resumed = run(cx, pool, config, &mut cursor, &AtomicBool::new(false)).unwrap();
            assert_eq!(
                (resumed.repaired, resumed.retry_len, resumed.deferred),
                (1, 0, 0)
            );
            assert!(cursor.history.after > 432 && cursor.history.after < 481);
            assert!(resumed.scanned <= usize::try_from(IDS_PER_BATCH).unwrap());
            assert!(resumed.attempted <= MAX_REPAIRS_PER_BATCH);
            let artifact = read_artifact(&path).unwrap().unwrap();
            assert_eq!(artifact.value["reason"], "after disk recovery");
            assert_eq!(artifact.value["operator_note"], "preserve this note");
            assert_eq!(
                artifact.value["released_ts"],
                source.artifact["released_ts"]
            );
            let repo = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            assert_eq!(
                committed_artifact(
                    &repo,
                    Some(&tree),
                    "projects/project/file_reservations/id-401-gaabb.json"
                )
                .unwrap()
                .unwrap()
                .bytes,
                artifact.bytes
            );
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync(
                    "SELECT released_ts FROM file_reservations WHERE id=401",
                    &[]
                )
                .unwrap()[0]
                    .get_as::<Option<i64>>(0)
                    .unwrap(),
                None
            );
            assert_eq!(
                conn.query_sync(
                    "SELECT released_ts FROM file_reservation_releases WHERE reservation_id=401",
                    &[]
                )
                .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                5_000_000
            );
            assert_eq!(
                conn.query_sync("SELECT COUNT(*) FROM file_reservations", &[])
                    .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                81
            );
        });
    }

    #[test]
    fn priority_discovery_is_bounded_and_reaches_sparse_ledger_releases() {
        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let future = mcp_agent_mail_db::now_micros() + 86_400_000_000;
            for id in (1..=260).chain(std::iter::once(9_000_000)) {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'bounded/{id}.rs', 1, 'active', 1000000, {future}, NULL)")).unwrap();
            }
            conn.execute_raw("INSERT INTO file_reservation_releases(reservation_id, released_ts) VALUES(9000000, 5000000)").unwrap();
            drop(conn);
            let mut position = ScanPosition::default();
            for expected in [128, 256] {
                assert!(
                    select_ids(cx, pool, &mut position, 16, true)
                        .unwrap()
                        .is_empty()
                );
                assert_eq!(position.after, expected);
                assert_eq!(position.ceiling, Some(9_000_000));
            }
            assert_eq!(
                select_ids(cx, pool, &mut position, 16, true).unwrap(),
                [9_000_000]
            );
            assert_eq!(position.after, 256, "selection cannot consume a release");
            advance(&mut position, 9_000_000);
            assert_eq!(position.ceiling, None);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("SELECT COUNT(*) FROM file_reservations", &[])
                    .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                262
            );
            assert_eq!(
                conn.query_sync(
                    "SELECT released_ts FROM file_reservations WHERE id=9000000",
                    &[]
                )
                .unwrap()[0]
                    .get_as::<Option<i64>>(0)
                    .unwrap(),
                None
            );
            assert!(!config.storage_root.join("projects").exists());
        });
    }

    fn seed_reservations(
        cx: &Cx,
        pool: &DbPool,
        ids: std::ops::RangeInclusive<i64>,
        expires_us: i64,
        released_us: Option<i64>,
    ) {
        let conn = outcome(block_on(pool.acquire(cx))).unwrap();
        let released = released_us.map_or_else(|| "NULL".to_owned(), |ts| ts.to_string());
        let rows = ids
            .map(|id| {
                format!(
                    "({id}, 71, 81, 'seeded/{id}.rs', 1, 'seeded', 1000000, {expires_us}, {released})"
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        conn.execute_raw(&format!(
            "INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES {rows}"
        ))
        .unwrap();
    }

    fn release_is_archived(config: &Config, id: i64) -> bool {
        let path = config
            .storage_root
            .join("projects/project/file_reservations")
            .join(reservation_artifact_filename(Some("aabb"), id));
        read_artifact(&path)
            .unwrap()
            .is_some_and(|artifact| artifact.value["released_ts"].is_string())
    }

    // br-bzzj0: 260 expired rows used to take three passes to walk past.
    #[test]
    fn priority_discovery_skips_expired_history() {
        super::super::tests::fixture(|cx, pool, _config| {
            let future = mcp_agent_mail_db::now_micros() + 86_400_000_000;
            seed_reservations(cx, pool, 1..=260, 9_000_000, Some(5_000_000));
            seed_reservations(cx, pool, 500..=500, future, Some(5_000_000));
            seed_reservations(cx, pool, 501..=501, future, None);
            let mut position = ScanPosition::default();
            assert_eq!(
                select_ids(cx, pool, &mut position, 16, true).unwrap(),
                [500]
            );
            advance(&mut position, 500);
            // The live, unreleased lease ends the round in one more page.
            assert!(
                select_ids(cx, pool, &mut position, 16, true)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(position.ceiling, None);
        });
    }

    #[test]
    fn long_history_round_rests_without_delaying_urgent_releases() {
        super::super::tests::fixture(|cx, pool, config| {
            let stop = AtomicBool::new(false);
            let future = mcp_agent_mail_db::now_micros() + 86_400_000_000;
            let started = Instant::now()
                .checked_sub(Duration::from_secs(100))
                .expect("the host has been up for 100 seconds");
            // The last page of a round that began 100 seconds ago.
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                history: ScanPosition {
                    after: 400,
                    ceiling: Some(401),
                },
                ..Default::default()
            };
            cursor.pace.begin(started);
            let last = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((last.scanned, last.repaired), (1, 1), "{last:?}");
            assert!(!last.budget_exhausted);
            assert_eq!(cursor.history.ceiling, None);
            assert!(cursor.pace.resting(Instant::now()));

            // Lost while history rests: one expired release, one that still
            // blocks other agents.
            seed_reservations(cx, pool, 402..=402, 9_000_000, Some(5_000_000));
            seed_reservations(cx, pool, 403..=403, future, Some(5_000_000));
            let resting = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((resting.scanned, resting.repaired), (1, 1), "{resting:?}");
            assert!(!resting.budget_exhausted, "{resting:?}");
            assert!(release_is_archived(config, 403));
            assert!(!release_is_archived(config, 402));

            // Once the rest lapses, history reaches the expired one too.
            cursor.pace.rest_until = Some(Instant::now());
            let resumed = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(resumed.repaired, 1, "{resumed:?}");
            assert!(release_is_archived(config, 402));
        });
    }

    #[test]
    fn resting_history_leaves_an_unfinished_priority_round_at_catch_up_cadence() {
        super::super::tests::fixture(|cx, pool, config| {
            let stop = AtomicBool::new(false);
            let future = mcp_agent_mail_db::now_micros() + 86_400_000_000;
            seed_reservations(cx, pool, 402..=601, future, None);
            seed_reservations(cx, pool, 602..=602, future, Some(5_000_000));
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                pace: HistoryPace {
                    rest_until: Some(Instant::now() + Duration::from_secs(3600)),
                    ..Default::default()
                },
                ..Default::default()
            };
            let first = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((first.scanned, cursor.priority.after), (0, 529));
            assert!(first.budget_exhausted, "128 live leases do not end a round");
            let second = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((second.scanned, second.repaired), (1, 1), "{second:?}");
            assert!(!second.budget_exhausted, "a finished round returns to idle");
            assert_eq!(cursor.priority.ceiling, None);
            assert_eq!((cursor.history.after, cursor.history.ceiling), (0, None));
            assert!(release_is_archived(config, 602));
            assert!(!release_is_archived(config, 401), "history kept resting");
        });
    }

    #[test]
    fn history_rest_is_proportional_bounded_and_waits_for_a_stable_result() {
        let start = Instant::now();
        let rest_after = |pace: &mut HistoryPace, round: Duration, deferred: usize| {
            pace.begin(start);
            pace.record_deferred(deferred);
            pace.finish(start + round);
            pace.rest_until
                .map(|until| until.saturating_duration_since(start + round))
        };
        let mut pace = HistoryPace::default();
        let round = Duration::from_secs(100);
        assert_eq!(
            rest_after(&mut pace, round, 0),
            Some(Duration::from_secs(1200))
        );
        assert!(pace.resting(start + Duration::from_secs(1299)));
        assert!(!pace.resting(start + Duration::from_secs(1300)));
        // Small mailboxes keep the worker's ordinary minute.
        assert_eq!(rest_after(&mut pace, Duration::from_secs(4), 0), None);
        assert_eq!(
            rest_after(&mut pace, Duration::from_secs(86_400), 0),
            Some(MAX_HISTORY_REST)
        );
        // New trouble gets one prompt second look, then waits like the rest.
        assert_eq!(rest_after(&mut pace, round, 3), None);
        assert_eq!(
            rest_after(&mut pace, round, 3),
            Some(Duration::from_secs(1200))
        );
        assert_eq!(rest_after(&mut pace, round, 0), None);
        // A round resumed from a checkpoint has no observed duration.
        let mut resumed = HistoryPace::default();
        resumed.record_deferred(1);
        resumed.finish(start + round);
        assert!(!resumed.resting(start + round));
    }

    #[test]
    fn priority_discovery_does_not_consume_candidates_beyond_the_write_budget() {
        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let future = mcp_agent_mail_db::now_micros() + 86_400_000_000;
            for id in 402..=421 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'bounded/{id}.rs', 1, 'released', 1000000, {future}, 5000000)")).unwrap();
            }
            drop(conn);
            let mut position = ScanPosition::default();
            let first = select_ids(cx, pool, &mut position, 16, true).unwrap();
            assert_eq!(first, (402..=417).collect::<Vec<_>>());
            assert_eq!(position.after, 0);
            // Only two of sixteen selected releases fit the ordinary priority
            // publication budget. The next pass must begin at the third.
            advance(&mut position, 402);
            advance(&mut position, 403);
            let next = select_ids(cx, pool, &mut position, 16, true).unwrap();
            assert_eq!(next, (404..=419).collect::<Vec<_>>());
            assert_eq!(position.after, 403);
            assert!(!config.storage_root.join("projects").exists());
        });
    }

    #[test]
    fn first_deferral_is_due_next_pass_and_repeated_contention_backs_off() {
        let now = Instant::now();
        let mut queue = RetryQueue::default();
        assert!(queue.defer(401, now));
        assert_eq!(queue.due(now), [401]);
        assert!(queue.defer(401, now));
        assert!(queue.due(now).is_empty());
        assert!(queue.due(now + Duration::from_millis(999)).is_empty());
        assert_eq!(queue.due(now + Duration::from_secs(1)), [401]);
        for _ in 0..100 {
            assert!(queue.defer(401, now));
        }
        assert_eq!(queue.pending.len(), 1);
        assert_eq!(queue.pending[0].ready_at, now + MAX_BACKOFF);
        queue.forget(401);
        assert!(queue.pending.is_empty());
    }

    #[test]
    fn full_queue_never_evicts_a_deferred_id_and_due_work_rotates_fairly() {
        let now = Instant::now();
        let mut queue = RetryQueue::default();
        for id in 1..=MAX_RETRY_IDS {
            assert!(queue.defer(i64::try_from(id).unwrap(), now));
        }
        assert!(!queue.defer(50_000, now));
        assert_eq!(queue.pending.len(), MAX_RETRY_IDS);
        assert!(queue.contains(1));
        let due = queue.due(now);
        assert_eq!(due, (1..=8).collect::<Vec<_>>());
        for id in due {
            assert!(queue.defer(id, now));
        }
        assert_eq!(queue.due(now), (9..=16).collect::<Vec<_>>());
        queue.forget(9);
        assert!(queue.defer(50_000, now));
        assert_eq!(queue.pending.len(), MAX_RETRY_IDS);
        assert!(queue.contains(1));
    }

    #[test]
    fn lock_and_io_backpressure_are_distinct_from_conflicting_or_cancelled_evidence() {
        assert!(transient(&StorageError::LockTimeout("held".into())));
        assert!(transient(
            &std::io::Error::from(std::io::ErrorKind::WouldBlock).into()
        ));
        assert!(transient(
            &std::io::Error::from(std::io::ErrorKind::TimedOut).into()
        ));
        assert!(!transient(&invalid("foreign generation")));
        assert!(!transient(
            &std::io::Error::from(std::io::ErrorKind::Interrupted).into()
        ));
        assert!(!transient(
            &std::io::Error::from(std::io::ErrorKind::PermissionDenied).into()
        ));
    }

    #[test]
    fn healthy_history_pages_find_a_lost_release_without_idle_pauses() {
        super::super::tests::fixture(|cx, pool, config| {
            let stop = AtomicBool::new(false);
            let initial = run(
                cx,
                pool,
                config,
                &mut ReservationReconcileCursor::default(),
                &stop,
            )
            .unwrap();
            assert_eq!(initial.repaired, 1);
            assert!(!initial.budget_exhausted);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..482 {
                conn.execute_raw(&format!(
                    "INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'healthy/{id}.rs', 1, 'unchanged', 1000000, 9000000, NULL)"
                )).unwrap();
            }
            conn.execute_raw(
                "INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES(482, 71, 81, 'lost/release.rs', 1, 'released', 1000000, 9000000, 5000000)"
            ).unwrap();
            drop(conn);
            let mut cursor = ReservationReconcileCursor::default();
            let path = config
                .storage_root
                .join("projects/project/file_reservations/id-482-gaabb.json");
            for after in [432, 464] {
                let page = run(cx, pool, config, &mut cursor, &stop).unwrap();
                assert_eq!((page.scanned, page.unchanged, page.repaired), (32, 32, 0));
                assert_eq!(page.verified_releases, usize::from(after == 432));
                assert_eq!((page.attempted, page.deferred, page.retry_len), (0, 0, 0));
                assert!(
                    page.budget_exhausted,
                    "unfinished healthy page needs catch-up"
                );
                assert_eq!(cursor.history.after, after);
                assert_eq!(cursor.history.ceiling, Some(482));
                assert!(!path.exists());
            }
            let final_page = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(
                (
                    final_page.scanned,
                    final_page.unchanged,
                    final_page.repaired
                ),
                (18, 17, 1)
            );
            assert_eq!(final_page.attempted, 1);
            assert!(
                !final_page.budget_exhausted,
                "do not spin into another history round"
            );
            assert_eq!(cursor.history.ceiling, None);
            let artifact = read_artifact(&path).unwrap().unwrap();
            assert_eq!(artifact.value["id"], 482);
            assert_eq!(artifact.value["db_generation"], "aabb");
            assert_eq!(timestamp(&artifact.value["released_ts"]), Some(5_000_000));
            let repo = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            assert_eq!(
                committed_artifact(
                    &repo,
                    Some(&tree),
                    "projects/project/file_reservations/id-482-gaabb.json",
                )
                .unwrap()
                .unwrap()
                .bytes,
                artifact.bytes,
            );
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("SELECT COUNT(*) FROM file_reservations", &[])
                    .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                82,
            );
            assert_eq!(
                conn.query_sync(
                    "SELECT released_ts FROM file_reservations WHERE id=482",
                    &[]
                )
                .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                5_000_000,
            );
        });
    }

    #[test]
    fn completed_history_does_not_wait_for_a_separate_priority_round() {
        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let future = mcp_agent_mail_db::now_micros() + 86_400_000_000;
            conn.execute_raw(&format!(
                "INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES(433, 71, 81, 'priority.rs', 1, 'released', 1000000, {future}, 5000000), (434, 71, 81, 'active.rs', 1, 'active', 1000000, {future}, NULL)"
            )).unwrap();
            drop(conn);
            let source = read_source(cx, pool, 433).unwrap().unwrap();
            assert!(
                publish_release(
                    cx,
                    pool,
                    config,
                    &source,
                    ReleaseTargets::WithOwnedAliases,
                    ReleaseAdmission::Immediate,
                    &mut false,
                    &mut ReservationArchiveState::default(),
                    &mut PassVerification::default(),
                )
                .unwrap()
            );
            // Both cursors captured the same upper bound, but priority has
            // one already-archived row to revisit while history finishes.
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                priority: ScanPosition {
                    after: 432,
                    ceiling: Some(434),
                },
                history: ScanPosition {
                    after: 433,
                    ceiling: Some(434),
                },
                ..Default::default()
            };
            let report = run(cx, pool, config, &mut cursor, &AtomicBool::new(false)).unwrap();
            assert_eq!(
                (report.scanned, report.unchanged, report.repaired),
                (2, 2, 0)
            );
            assert_eq!(
                (report.attempted, report.deferred, report.retry_len),
                (0, 0, 0)
            );
            assert_eq!(cursor.history.ceiling, None);
            assert_eq!(cursor.priority.ceiling, Some(434));
            assert!(
                !report.budget_exhausted,
                "finished history must leave fast catch-up"
            );
            assert!(
                !config
                    .storage_root
                    .join("projects/project/file_reservations/id-434-gaabb.json")
                    .exists()
            );
        });
    }

    #[test]
    fn conflicting_history_page_does_not_gain_fast_discovery_cadence() {
        super::super::tests::fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, before) = super::super::tests::seed_artifact(config, &source, "aabb", true);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..482 {
                conn.execute_raw(&format!(
                    "INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'healthy/{id}.rs', 1, 'unchanged', 1000000, 9000000, NULL)"
                )).unwrap();
            }
            drop(conn);
            let mut cursor = ReservationReconcileCursor::default();
            let page = run(cx, pool, config, &mut cursor, &AtomicBool::new(false)).unwrap();
            assert_eq!((page.scanned, page.unchanged, page.deferred), (32, 31, 1));
            assert_eq!((page.attempted, page.repaired, page.retry_len), (0, 0, 0));
            assert!(!page.budget_exhausted);
            assert_eq!(cursor.history.after, 432);
            assert_eq!(cursor.history.ceiling, Some(481));
            assert_eq!(fs::read(path).unwrap(), before);
        });
    }

    #[test]
    fn busy_fence_stops_at_one_due_retry_and_preserves_the_rest_of_the_queue() {
        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let future = mcp_agent_mail_db::now_micros() + 86_400_000_000;
            for id in 402..=403 {
                conn.execute_raw(&format!(
                    "INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) \
                     VALUES({id}, 71, 81, 'retry/{id}.rs', 1, 'released', 1000000, {future}, 5000000)"
                )).unwrap();
            }
            drop(conn);
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ..Default::default()
            };
            for id in [401, 402] {
                assert!(cursor.retries.defer(id, Instant::now()));
            }
            let stop = AtomicBool::new(false);
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let owner = std::thread::spawn(move || {
                crate::with_archive_snapshot_publication_fence(|| {
                    ready_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(20))
                })
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let first = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert!(first.publication_fence_busy);
            assert_eq!(
                (first.scanned, first.deferred_transient, first.retry_len),
                (1, 1, 2)
            );
            assert!(!first.scan_advanced);
            let pending = |cursor: &ReservationReconcileCursor| {
                cursor
                    .retries
                    .pending
                    .iter()
                    .map(|item| (item.id, item.attempts, item.ready_at))
                    .collect::<Vec<_>>()
            };
            let before = pending(&cursor);
            assert_eq!((before[0].0, before[0].1), (402, 0));
            assert_eq!((before[1].0, before[1].1), (401, 1));
            let blocked = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert!(blocked.publication_fence_busy);
            assert_eq!(
                (blocked.scanned, blocked.deferred, blocked.retry_len),
                (0, 0, 2)
            );
            assert_eq!(pending(&cursor), before);
            assert!(!blocked.scan_advanced);
            release_tx.send(()).unwrap();
            owner.join().unwrap().unwrap();

            // Expire the individual cooldown without relying on wall time.
            cursor.retries.pending.back_mut().unwrap().ready_at = Instant::now();
            let resumed = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert!(!resumed.publication_fence_busy);
            assert_eq!(
                (resumed.repaired, resumed.deferred, resumed.retry_len),
                (3, 0, 0)
            );
        });
    }

    #[test]
    fn busy_release_is_repaired_before_history_wrap_with_current_live_metadata() {
        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..482 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'active/{id}.rs', 1, 'unchanged', 1000000, 9000000, NULL)")).unwrap();
            }
            drop(conn);
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, before) = super::super::tests::seed_artifact(config, &source, "aabb", false);
            let archive = crate::ensure_archive(config, "project").unwrap();
            let process = crate::archive_process_lock(&archive).unwrap();
            let held = process.lock().unwrap();
            let mut cursor = ReservationReconcileCursor::default();
            let stop = AtomicBool::new(false);
            let first = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(first.scanned, 32);
            assert!(!first.publication_fence_busy, "project contention is local");
            assert_eq!(first.deferred_transient, 1);
            assert_eq!(first.retry_len, 1);
            assert_eq!(first.repaired, 0);
            assert_eq!(cursor.history.after, 432);
            assert_eq!(cursor.history.ceiling, Some(481));
            assert_eq!(fs::read(&path).unwrap(), before);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE file_reservations SET reason='after contention' WHERE id=401")
                .unwrap();
            drop(conn);
            drop(held);
            let resumed = run(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(
                resumed.repaired, 1,
                "must not wait for the history round to wrap"
            );
            assert_eq!(resumed.retry_len, 0);
            assert!(cursor.history.after > 432 && cursor.history.after < 481);
            assert!(resumed.scanned <= usize::try_from(IDS_PER_BATCH).unwrap());
            assert!(resumed.attempted <= MAX_REPAIRS_PER_BATCH);
            let artifact = read_artifact(&path).unwrap().unwrap();
            assert_eq!(artifact.value["reason"], "after contention");
            assert_eq!(artifact.value["operator_note"], "preserve this note");
            assert_eq!(
                artifact.value["released_ts"],
                source.artifact["released_ts"]
            );
            let repo = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            assert_eq!(
                committed_artifact(
                    &repo,
                    Some(&tree),
                    "projects/project/file_reservations/id-401-gaabb.json"
                )
                .unwrap()
                .unwrap()
                .bytes,
                artifact.bytes
            );
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync(
                    "SELECT released_ts FROM file_reservations WHERE id=401",
                    &[]
                )
                .unwrap()[0]
                    .get_as::<Option<i64>>(0)
                    .unwrap(),
                None
            );
            assert_eq!(
                conn.query_sync(
                    "SELECT released_ts FROM file_reservation_releases WHERE reservation_id=401",
                    &[]
                )
                .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                5_000_000
            );
            assert_eq!(
                conn.query_sync("SELECT COUNT(*) FROM file_reservations", &[])
                    .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                81
            );
        });
    }

    fn recurring_fence_contention_converges_before_the_next_publisher(direct: bool) {
        use std::sync::{Arc, mpsc};

        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..562 {
                conn.execute_raw(&format!(
                    "INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'active/{id}.rs', 1, 'active', 1000000, 9000000, NULL)"
                )).unwrap();
            }
            drop(conn);
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, before) = super::super::tests::seed_artifact(config, &source, "aabb", false);
            let relative = "projects/project/file_reservations/id-401-gaabb.json";
            crate::flush_async_commits();
            crate::commit_paths_with_retry(
                &config.storage_root,
                config,
                "test: stale reservation release",
                &[relative],
            )
            .unwrap();
            let repo = Repository::open(&config.storage_root).unwrap();
            let head_before = repo.head().unwrap().target();

            let writer_root = config.storage_root.clone();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (opening_tx, opening_rx) = mpsc::channel();
            let (observed_ready_tx, observed_ready_rx) = mpsc::channel();
            let (second_ready_tx, second_ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let finished = Arc::new(AtomicBool::new(false));
            let writer_finished = Arc::clone(&finished);
            let writer = std::thread::spawn(move || {
                let admit = || {
                    if direct {
                        crate::admit_direct_publication(
                            &writer_root,
                            Instant::now() + Duration::from_secs(5),
                            &mut || false,
                        )
                        .unwrap()
                    } else {
                        crate::ArchiveMutationGuard::begin_at(&writer_root)
                    }
                };
                let held = admit();
                ready_tx.send(()).unwrap();
                opening_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let wait_for_repair = || {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire) == 0
                        && !writer_finished.load(Ordering::Acquire)
                        && Instant::now() < deadline
                    {
                        std::thread::yield_now();
                    }
                    crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire) != 0
                };
                let readiness_registered = wait_for_repair();
                drop(held);
                if !readiness_registered {
                    return (false, false);
                }
                observed_ready_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                // Consume the readiness opening before source preparation.
                // That observation must not substitute for real admission.
                let second = admit();
                second_ready_tx.send(()).unwrap();
                let publication_registered = wait_for_repair();
                drop(second);
                if publication_registered {
                    // Exercise the native reacquisition after a second busy
                    // window. If this publisher barges ahead of the actual
                    // release, keep its third hold until the pass reports;
                    // later cleanup cannot accidentally satisfy the test.
                    let third = admit();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    drop(third);
                }
                (readiness_registered, publication_registered)
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let stop = AtomicBool::new(false);
            let mut cursor = ReservationReconcileCursor::default();
            let first = cursor
                .reconcile_checkpointed(cx, pool, config, &stop)
                .unwrap();
            assert_eq!(
                (
                    first.scanned,
                    first.repaired,
                    first.deferred_transient,
                    first.retry_len
                ),
                (1, 0, 1, 1)
            );
            assert!(first.publication_fence_busy);
            assert_eq!(cursor.history.after, 401);
            let retry = cursor.retries.pending.front().unwrap();
            let pending_before = (retry.id, retry.attempts, retry.ready_at);
            assert_eq!((retry.id, retry.attempts), (401, 0));
            let positions = |cursor: &ReservationReconcileCursor| {
                (
                    cursor.priority.after,
                    cursor.priority.ceiling,
                    cursor.history.after,
                    cursor.history.ceiling,
                )
            };
            let positions_before = positions(&cursor);
            let epoch_before = crate::archive_mutation_epoch();
            let stamp_path = config
                .storage_root
                .join(".git")
                .join(crate::ARCHIVE_EPOCH_FILE_NAME);
            let stamp_before = fs::read(&stamp_path).unwrap();
            for _ in 0..3 {
                let repeated = cursor
                    .reconcile_checkpointed(cx, pool, config, &stop)
                    .unwrap();
                assert!(repeated.publication_fence_busy);
                assert_eq!(
                    (
                        repeated.scanned,
                        repeated.attempted,
                        repeated.repaired,
                        repeated.deferred,
                        repeated.retry_len
                    ),
                    (0, 0, 0, 0, 1)
                );
                assert!(!repeated.scan_advanced);
                let retry = cursor.retries.pending.front().unwrap();
                assert_eq!((retry.id, retry.attempts, retry.ready_at), pending_before);
                assert_eq!(positions(&cursor), positions_before);
                assert_eq!(crate::archive_mutation_epoch(), epoch_before);
                assert_eq!(fs::read(&stamp_path).unwrap(), stamp_before);
                assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
            }
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(repo.head().unwrap().target(), head_before);

            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET reason='after repeated fence contention' WHERE id=401",
            )
            .unwrap();
            drop(conn);
            let readiness_observed = Arc::new(AtomicBool::new(false));
            let observer_readiness = Arc::clone(&readiness_observed);
            let observer = ObserveBoundary::new(move |boundary| {
                if boundary == Boundary::FenceReady {
                    assert!(!observer_readiness.swap(true, Ordering::AcqRel));
                    assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
                    observed_ready_tx.send(()).unwrap();
                    second_ready_rx
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
            });
            opening_tx.send(()).unwrap();
            let resumed = cursor.reconcile_checkpointed(cx, pool, config, &stop);
            drop(observer);
            finished.store(true, Ordering::Release);
            let _ = release_tx.send(());
            let registrations = writer.join().unwrap();
            assert_eq!(
                registrations,
                (true, true),
                "readiness and actual publication each need a cooperative turn"
            );
            assert!(readiness_observed.load(Ordering::Acquire));
            let resumed = resumed.unwrap();
            assert!(!resumed.publication_fence_busy);
            assert_eq!(
                (resumed.repaired, resumed.retry_len, resumed.deferred),
                (1, 0, 0)
            );
            assert!(cursor.history.after > 401 && cursor.history.after < 561);
            assert!(resumed.scanned <= usize::try_from(IDS_PER_BATCH).unwrap());
            assert!(resumed.attempted <= MAX_REPAIRS_PER_BATCH);

            let artifact = read_artifact(&path).unwrap().unwrap();
            assert_eq!(artifact.value["reason"], "after repeated fence contention");
            assert_eq!(artifact.value["operator_note"], "preserve this note");
            assert_eq!(
                artifact.value["released_ts"],
                source.artifact["released_ts"]
            );
            let tree = head_tree(&repo).unwrap().unwrap();
            assert_eq!(
                committed_artifact(&repo, Some(&tree), relative)
                    .unwrap()
                    .unwrap()
                    .bytes,
                artifact.bytes
            );
            let repaired_head = repo.head().unwrap().target();
            assert_ne!(repaired_head, head_before);
            let mut fresh = ReservationReconcileCursor::default();
            let unchanged = run(cx, pool, config, &mut fresh, &stop).unwrap();
            assert_eq!(
                (unchanged.repaired, unchanged.retry_len, unchanged.deferred),
                (0, 0, 0)
            );
            assert_eq!(fs::read(&path).unwrap(), artifact.bytes);
            assert_eq!(repo.head().unwrap().target(), repaired_head);
            assert_eq!(crate::archive_mutations_active(), 0);
            assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
            assert_eq!(crate::DIRECT_FENCE_WAITERS.load(Ordering::Acquire), 0);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync(
                    "SELECT released_ts FROM file_reservations WHERE id=401",
                    &[]
                )
                .unwrap()[0]
                    .get_as::<Option<i64>>(0)
                    .unwrap(),
                None
            );
            assert_eq!(
                conn.query_sync(
                    "SELECT released_ts FROM file_reservation_releases WHERE reservation_id=401",
                    &[]
                )
                .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                5_000_000
            );
        });
    }

    #[test]
    fn recurring_release_contention_converges_before_background_reacquisition() {
        recurring_fence_contention_converges_before_the_next_publisher(false);
    }

    #[test]
    fn recurring_release_contention_converges_before_direct_reacquisition() {
        recurring_fence_contention_converges_before_the_next_publisher(true);
    }

    #[test]
    fn retained_release_admissions_are_bounded_before_any_publication_succeeds() {
        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..404 {
                conn.execute_raw(&format!(
                    "INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'released/{id}.rs', 1, 'released', 1000000, 9000000, 5000000)"
                )).unwrap();
            }
            drop(conn);
            let archive = crate::ensure_archive(config, "project").unwrap();
            crate::flush_async_commits();
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ..Default::default()
            };
            for id in 401..404 {
                assert!(cursor.retries.defer(id, Instant::now()));
            }
            // Shared-fence refusal stops after one ID. Hold only this
            // project's real mutex to exercise the separate two-admission
            // budget while unrelated publication remains available.
            let process = crate::archive_process_lock(&archive).unwrap();
            let held = process.lock().unwrap();
            let stop = AtomicBool::new(false);
            let blocked = cursor.reconcile_checkpointed(cx, pool, config, &stop);
            drop(held);
            let blocked = blocked.unwrap();
            assert!(
                !blocked.publication_fence_busy,
                "project contention is local"
            );
            assert_eq!((blocked.scanned, blocked.deferred_transient), (2, 2));
            assert_eq!(
                (blocked.attempted, blocked.repaired, blocked.retry_len),
                (0, 0, 3)
            );
            assert!(blocked.budget_exhausted);
            assert_eq!(
                cursor
                    .retries
                    .pending
                    .iter()
                    .map(|retry| (retry.id, retry.attempts))
                    .collect::<Vec<_>>(),
                [(403, 0), (401, 1), (402, 1)],
                "unattempted work must retain its turn ahead of cooling retries"
            );
            let directory = config
                .storage_root
                .join("projects/project/file_reservations");
            for id in 401..404 {
                assert!(
                    !directory
                        .join(reservation_artifact_filename(Some("aabb"), id))
                        .exists()
                );
            }
            assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
            for retry in &mut cursor.retries.pending {
                retry.ready_at = Instant::now();
            }
            let first = cursor
                .reconcile_checkpointed(cx, pool, config, &stop)
                .unwrap();
            assert_eq!((first.repaired, first.deferred, first.retry_len), (2, 0, 1));
            for (id, published) in [(403, true), (401, true), (402, false)] {
                assert_eq!(
                    directory
                        .join(reservation_artifact_filename(Some("aabb"), id))
                        .exists(),
                    published,
                    "the unattempted release must publish before cooling retries"
                );
            }
            let second = cursor
                .reconcile_checkpointed(cx, pool, config, &stop)
                .unwrap();
            assert_eq!(
                (second.repaired, second.deferred, second.retry_len),
                (1, 0, 0)
            );
            let repo = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            for id in 401..404 {
                let name = reservation_artifact_filename(Some("aabb"), id);
                let artifact = read_artifact(&directory.join(&name)).unwrap().unwrap();
                assert_eq!(artifact.value["id"], id);
                assert_eq!(artifact.value["db_generation"], "aabb");
                assert_eq!(timestamp(&artifact.value["released_ts"]), Some(5_000_000));
                assert_eq!(
                    committed_artifact(
                        &repo,
                        Some(&tree),
                        &format!("projects/project/file_reservations/{name}")
                    )
                    .unwrap()
                    .unwrap()
                    .bytes,
                    artifact.bytes
                );
            }
            let repaired_head = repo.head().unwrap().target();
            let mut fresh = ReservationReconcileCursor::default();
            let idle = run(cx, pool, config, &mut fresh, &stop).unwrap();
            assert_eq!(
                (idle.attempted, idle.repaired, idle.deferred, idle.retry_len),
                (0, 0, 0, 0)
            );
            assert_eq!(repo.head().unwrap().target(), repaired_head);
            assert_eq!(crate::archive_mutations_active(), 0);
            assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
        });
    }

    #[test]
    fn saturated_cooling_queue_does_not_consume_unretained_scan_work() {
        super::super::tests::fixture(|cx, pool, config| {
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ..Default::default()
            };
            let now = Instant::now();
            for id in 1..=MAX_RETRY_IDS {
                let id = 10_000 + i64::try_from(id).unwrap();
                assert!(cursor.retries.defer(id, now));
                cursor.retries.pending.back_mut().unwrap().ready_at = now + MAX_BACKOFF;
            }
            let report = run(cx, pool, config, &mut cursor, &AtomicBool::new(false)).unwrap();
            assert_eq!(report.scanned, 0);
            assert_eq!(report.attempted, 0);
            assert_eq!(report.retry_len, MAX_RETRY_IDS);
            assert!(report.budget_exhausted);
            assert!(!cursor.has_retry_capacity());
            assert_eq!(cursor.next_retry_at(), Some(now + MAX_BACKOFF));
            assert_eq!(cursor.history.after, 0);
            assert!(!config.storage_root.join("projects").exists());
        });
    }

    #[test]
    fn retry_debt_cannot_bypass_shutdown_or_query_only_admission() {
        super::super::tests::fixture(|cx, pool, config| {
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ..Default::default()
            };
            assert!(cursor.retries.defer(401, Instant::now()));
            let stopped = run(cx, pool, config, &mut cursor, &AtomicBool::new(true)).unwrap();
            assert!(stopped.interrupted);
            assert_eq!(stopped.scanned, 0);
            assert_eq!(stopped.retry_len, 1);
            let readonly = DbPool::new_query_only(&mcp_agent_mail_db::DbPoolConfig {
                database_url: config.database_url.clone(),
                storage_root: Some(config.storage_root.clone()),
                min_connections: 1,
                max_connections: 1,
                ..Default::default()
            })
            .unwrap();
            assert!(
                run(cx, &readonly, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap_err()
                    .contains("query-only")
            );
            assert!(cursor.retries.contains(401));
            assert!(!config.storage_root.join("projects").exists());
        });
    }

    #[test]
    fn retained_retries_leave_write_slots_for_unexpired_releases_and_history() {
        super::super::tests::fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let future = mcp_agent_mail_db::now_micros() + 86_400_000_000;
            for (id, expires) in [
                (402, 9_000_000),
                (403, 9_000_000),
                (900, future),
                (901, future),
            ] {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'retry/{id}.rs', 1, 'released', 1000000, {expires}, 5000000)")).unwrap();
            }
            drop(conn);
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ..Default::default()
            };
            assert!(cursor.retries.defer(401, Instant::now()));
            assert!(cursor.retries.defer(402, Instant::now()));
            let report = run(cx, pool, config, &mut cursor, &AtomicBool::new(false)).unwrap();
            assert_eq!(report.repaired, 4);
            assert_eq!(report.attempted, 4);
            assert_eq!(
                report.scanned, 4,
                "scan duplicates must not be attempted twice"
            );
            assert_eq!(report.retry_len, 0);
            let dir = config
                .storage_root
                .join("projects/project/file_reservations");
            for id in [401, 402, 403, 900] {
                assert!(
                    dir.join(reservation_artifact_filename(Some("aabb"), id))
                        .is_file()
                );
            }
            assert!(
                !dir.join(reservation_artifact_filename(Some("aabb"), 901))
                    .exists()
            );
        });
    }

    #[test]
    fn conflicting_retry_withdraws_debt_without_overwriting_evidence() {
        super::super::tests::fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, before) = super::super::tests::seed_artifact(config, &source, "aabb", true);
            let mut cursor = ReservationReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ..Default::default()
            };
            assert!(cursor.retries.defer(401, Instant::now()));
            let report = run(cx, pool, config, &mut cursor, &AtomicBool::new(false)).unwrap();
            assert_eq!(report.deferred, 1);
            assert_eq!(report.deferred_transient, 0);
            assert_eq!(report.retry_len, 0);
            assert_eq!(report.attempted, 0);
            assert_eq!(report.repaired, 0);
            assert_eq!(fs::read(path).unwrap(), before);
        });
    }
}
