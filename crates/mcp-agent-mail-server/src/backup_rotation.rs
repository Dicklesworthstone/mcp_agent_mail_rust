//! Bounded retention for backups of the configured database.
//!
//! Background: every SQLite corruption, reconstruction, or archive-reconcile
//! cycle creates a dated backup file (e.g., `storage.sqlite3.corrupt-20260419_...`).
//! Without rotation these accumulate forever. The 2026-04-19 incident had
//! 25 `.corrupt-*`, 17 `.reconstruct-failed-*`, and 40+ `.archive-reconcile-*`
//! files totaling ~1.3 GB in a single storage_root.
//!
//! This module keeps the N most recent of each *kind* and quarantines the
//! rest by moving incident evidence into `doctor/reclaimable/rotation-<ts>[-<n>]/`.
//! On Unix, dated periodic `.bak` generations are instead deleted by default
//! only after a newer fully verified snapshot authorizes reclamation. Previously
//! staged periodic generations share that keep window and safety boundary.
//! An explicit false `AM_BACKUP_ROTATION_DELETE` preserves move-only retention;
//! the automatic producer then stops at its publication budget. Kinds are classified by filename
//! suffix pattern so we never touch the live DB (`storage.sqlite3`), the
//! Codex sidecar DB, or unrelated files.
//!
//! Default `keep_per_kind = 3`; override via `AM_BACKUP_KEEP_COUNT`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use tracing::{debug, info, warn};

use crate::integrity_guard::BackupParentAdmission;

#[cfg(unix)]
use mcp_agent_mail_db::recovery_retention::{
    CompletedReclaimMove, ReclaimDirectory as RotationQuarantine,
};

/// How many of each kind to keep when rotating. Override via
/// `AM_BACKUP_KEEP_COUNT`. Floor of 1 (keep the most recent no matter what).
const DEFAULT_KEEP_PER_KIND: usize = 3;
const MIN_KEEP_PER_KIND: usize = 1;
const PERIODIC_BYTES_FLOOR: u64 = 512 * 1024 * 1024;
#[cfg(unix)]
const MAX_RECLAIM_FILES_PER_PASS: usize = 128;
#[cfg(unix)]
const MAX_RECLAIM_DIRECTORIES_PER_PASS: usize = 128;
/// Wall-clock limit on the rotation pass a cold start waits for.
///
/// That pass runs before the listener binds, and every reclaimed entry costs a
/// scan of `/proc`. Past this budget the pass stops reclaiming and the
/// background loop takes the rest.
pub const COLD_START_ROTATION_BUDGET: Duration = Duration::from_secs(1);
/// Background reclamation also yields between verified operations. An
/// individual synchronous verification may finish after this soft deadline.
pub const BACKGROUND_ROTATION_BUDGET: Duration = Duration::from_secs(1);
const MAX_INVENTORY_ENTRIES: usize = 16_384;
#[cfg(any(not(unix), test))]
const MAX_QUARANTINE_LEAF_ATTEMPTS: u32 = 128;

#[derive(Clone, Copy)]
struct RotationWorkBudget {
    deadline: Option<Instant>,
    finish_first_unit: bool,
    inventory_entries: usize,
    #[cfg(unix)]
    empty_directories: usize,
}

impl RotationWorkBudget {
    const fn strict(deadline: Option<Instant>) -> Self {
        Self {
            deadline,
            finish_first_unit: false,
            inventory_entries: MAX_INVENTORY_ENTRIES,
            #[cfg(unix)]
            empty_directories: MAX_RECLAIM_DIRECTORIES_PER_PASS,
        }
    }

    fn background(budget: Duration) -> Self {
        Self {
            finish_first_unit: cfg!(unix),
            ..Self::strict(Instant::now().checked_add(budget))
        }
    }

    fn admit_first_unit(self, entered: Instant) -> Option<Instant> {
        (self.finish_first_unit && self.deadline.is_some_and(|deadline| entered < deadline))
            .then_some(entered)
    }
}

// Lifted to the db crate (GH#210) so the MCP `health_check` retention block
// (tools crate, which cannot depend on this crate) and `am doctor health`
// consume the SAME classifier and inventory. Re-exported here so rotation
// call sites and downstream consumers keep compiling unchanged.
pub use mcp_agent_mail_db::recovery_retention::{
    BackupInventory, BackupInventoryArtifact, BackupKind, classify_backup_file,
    inspect_storage_backups,
};

/// Monotone budget evidence for a rotation pass. A deadline may be reached
/// by the final admitted operation without leaving any deferred work.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RotationBudgetState {
    #[default]
    WithinBudget,
    WorkDeferred,
    DeadlineReached,
    DeadlineWithDeferredWork,
}

/// Report returned by `rotate_storage_backups`. One entry per non-empty kind.
///
/// "Staged" means moved into a `doctor/reclaimable/rotation-<ts>[-<n>]/`
/// quarantine directory; "deleted" means its pathname was durably unlinked.
/// Superseded periodic generations can be deleted by default under verified
/// snapshot admission; other kinds require explicit `AM_BACKUP_ROTATION_DELETE`
/// opt-in.
/// Staged bytes are *not* reclaimed disk. On Unix, staging also requires the
/// source-file and parent-directory syncs and identity checks to complete.
/// A rename followed by failed sync or validation is separately unconfirmed:
/// it is neither a successful stage nor an entry left at its source.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RotateReport {
    /// Empty native rotation directories durably removed, separate from
    /// backup payload counts and bytes. Nonempty recovery evidence is retained.
    pub empty_directories_deleted: usize,
    /// Entries not moved or deleted by this pass, including refused operations.
    pub kept: usize,
    /// Observed logical lengths still retained at their inventoried paths.
    pub bytes_kept: u64,
    pub staged: usize,
    pub deleted: usize,
    pub bytes_staged: u64,
    pub bytes_deleted: u64,
    /// Allocated bytes of successfully unlinked, single-link files. This is
    /// not a measurement of the filesystem's free-space delta. Files with
    /// incomplete reader visibility do not contribute to this total.
    pub bytes_reclaimed: u64,
    /// Completed unlinks whose external reader inventory was incomplete.
    /// This includes completed unlinks with unconfirmed directory durability;
    /// surviving descriptors and mappings can still retain the inode's blocks.
    pub unlinks_with_unobserved_readers: usize,
    pub bytes_unlinked_with_unobserved_readers: u64,
    pub unconfirmed_deletions: usize,
    pub bytes_unconfirmed_deletions: u64,
    pub unconfirmed_moves: usize,
    pub bytes_unconfirmed_moves: u64,
    /// At least one path could not be inventoried. Byte totals are then known
    /// lower bounds; inaccessible evidence is never treated as zero bytes.
    pub inventory_incomplete: bool,
    /// Namespace, inventory, or snapshot admission was unavailable, or a
    /// completed mutation has unconfirmed durability. A quota refusal following
    /// this pass must not authorize a repair export.
    pub admission_refused: bool,
    /// Budget exhaustion and deferred work remain distinct: neither means
    /// reclamation failed or authorizes a repair export.
    pub budget_state: RotationBudgetState,
    /// An unchanged complete bounded search found no verified pin. This may
    /// reach the existing one-shot repair-export gate, never deletion.
    pub completed_pin_search_without_match: bool,
    /// Periodic images removed from inside the newest-image window, because
    /// the publication budget was still exhausted when the pass reached them.
    pub window_images_deleted: usize,
    pub failures: Vec<RotationFailure>,
    pub per_kind: BTreeMap<&'static str, RotateKindSummary>,
}

impl RotateReport {
    #[must_use]
    pub const fn deadline_reached(&self) -> bool {
        matches!(
            self.budget_state,
            RotationBudgetState::DeadlineReached | RotationBudgetState::DeadlineWithDeferredWork
        )
    }

    #[must_use]
    pub const fn work_deferred(&self) -> bool {
        matches!(
            self.budget_state,
            RotationBudgetState::WorkDeferred | RotationBudgetState::DeadlineWithDeferredWork
        )
    }

    fn note_deadline(&mut self) {
        self.budget_state = if self.work_deferred() {
            RotationBudgetState::DeadlineWithDeferredWork
        } else {
            RotationBudgetState::DeadlineReached
        };
    }

    fn defer_work(&mut self) {
        self.budget_state = if self.deadline_reached() {
            RotationBudgetState::DeadlineWithDeferredWork
        } else {
            RotationBudgetState::WorkDeferred
        };
    }

    /// Confirmed completed evictions. Unconfirmed moves are reported separately
    /// and must never be silently promoted into successful staging counts.
    #[must_use]
    pub const fn evicted(&self) -> usize {
        self.staged.saturating_add(self.deleted)
    }

    /// Known logical bytes at retained paths, including quarantined and
    /// incompletely staged files. Unconfirmed unlinks have their own counter;
    /// unlinked bytes possibly held by unobserved readers are also separate.
    #[must_use]
    pub const fn bytes_retained(&self) -> u64 {
        self.bytes_kept
            .saturating_add(self.bytes_staged)
            .saturating_add(self.bytes_unconfirmed_moves)
    }

    fn record_failure(&mut self, failure: RotationFailure) {
        // A completed namespace operation with uncertain durability is not
        // evidence of reusable publication capacity. Stop this pass before
        // another mutation can build on the unconfirmed result.
        self.admission_refused |= failure.rename_completed || failure.deletion_completed;
        self.failures.push(failure);
    }

    fn add_kind(&mut self, kind: &'static str, summary: &RotateKindSummary) {
        self.admission_refused |=
            summary.unconfirmed_moves > 0 || summary.unconfirmed_deletions > 0;
        if summary == &RotateKindSummary::default() {
            return;
        }
        self.kept = self.kept.saturating_add(summary.kept);
        self.bytes_kept = self.bytes_kept.saturating_add(summary.bytes_kept);
        self.staged = self.staged.saturating_add(summary.staged);
        self.deleted = self.deleted.saturating_add(summary.deleted);
        self.bytes_staged = self.bytes_staged.saturating_add(summary.bytes_staged);
        self.bytes_deleted = self.bytes_deleted.saturating_add(summary.bytes_deleted);
        self.bytes_reclaimed = self.bytes_reclaimed.saturating_add(summary.bytes_reclaimed);
        self.unlinks_with_unobserved_readers = self
            .unlinks_with_unobserved_readers
            .saturating_add(summary.unlinks_with_unobserved_readers);
        self.bytes_unlinked_with_unobserved_readers = self
            .bytes_unlinked_with_unobserved_readers
            .saturating_add(summary.bytes_unlinked_with_unobserved_readers);
        self.unconfirmed_moves = self
            .unconfirmed_moves
            .saturating_add(summary.unconfirmed_moves);
        self.bytes_unconfirmed_moves = self
            .bytes_unconfirmed_moves
            .saturating_add(summary.bytes_unconfirmed_moves);
        self.unconfirmed_deletions = self
            .unconfirmed_deletions
            .saturating_add(summary.unconfirmed_deletions);
        self.bytes_unconfirmed_deletions = self
            .bytes_unconfirmed_deletions
            .saturating_add(summary.bytes_unconfirmed_deletions);
        let total = self.per_kind.entry(kind).or_default();
        total.kept = total.kept.saturating_add(summary.kept);
        total.bytes_kept = total.bytes_kept.saturating_add(summary.bytes_kept);
        total.staged = total.staged.saturating_add(summary.staged);
        total.deleted = total.deleted.saturating_add(summary.deleted);
        total.bytes_staged = total.bytes_staged.saturating_add(summary.bytes_staged);
        total.bytes_deleted = total.bytes_deleted.saturating_add(summary.bytes_deleted);
        total.bytes_reclaimed = total
            .bytes_reclaimed
            .saturating_add(summary.bytes_reclaimed);
        total.unlinks_with_unobserved_readers = total
            .unlinks_with_unobserved_readers
            .saturating_add(summary.unlinks_with_unobserved_readers);
        total.bytes_unlinked_with_unobserved_readers = total
            .bytes_unlinked_with_unobserved_readers
            .saturating_add(summary.bytes_unlinked_with_unobserved_readers);
        total.unconfirmed_moves = total
            .unconfirmed_moves
            .saturating_add(summary.unconfirmed_moves);
        total.bytes_unconfirmed_moves = total
            .bytes_unconfirmed_moves
            .saturating_add(summary.bytes_unconfirmed_moves);
        total.unconfirmed_deletions = total
            .unconfirmed_deletions
            .saturating_add(summary.unconfirmed_deletions);
        total.bytes_unconfirmed_deletions = total
            .bytes_unconfirmed_deletions
            .saturating_add(summary.bytes_unconfirmed_deletions);
    }
}

/// An incomplete operation, including whether the atomic rename took place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationFailure {
    pub source: PathBuf,
    pub rename_completed: bool,
    pub deletion_completed: bool,
    /// A completed unlink had incomplete external reader visibility.
    pub reader_inventory_incomplete: bool,
    /// Requested spelling, not a guarantee that a concurrently renamed parent
    /// can still be reached through this path. Never use it for blind rollback.
    pub requested_destination: Option<PathBuf>,
    pub error: String,
}

impl RotationFailure {
    fn from_error(source: &Path, error: &std::io::Error) -> Self {
        #[cfg(unix)]
        let requested_destination = CompletedReclaimMove::from_io_error(error)
            .map(|completed| completed.requested_destination().to_path_buf());
        #[cfg(not(unix))]
        let requested_destination: Option<PathBuf> = None;
        Self {
            source: source.to_path_buf(),
            rename_completed: requested_destination.is_some(),
            #[cfg(unix)]
            deletion_completed:
                mcp_agent_mail_db::recovery_retention::CompletedReclaimDelete::from_io_error(error)
                    .is_some(),
            #[cfg(not(unix))]
            deletion_completed: false,
            #[cfg(unix)]
            reader_inventory_incomplete:
                mcp_agent_mail_db::recovery_retention::CompletedReclaimDelete::from_io_error(error)
                    .is_some_and(|completed| completed.bytes().reader_inventory_incomplete),
            #[cfg(not(unix))]
            reader_inventory_incomplete: false,
            requested_destination,
            error: error.to_string(),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RotateKindSummary {
    pub kept: usize,
    pub bytes_kept: u64,
    pub staged: usize,
    pub deleted: usize,
    pub bytes_staged: u64,
    pub bytes_deleted: u64,
    pub bytes_reclaimed: u64,
    pub unlinks_with_unobserved_readers: usize,
    pub bytes_unlinked_with_unobserved_readers: u64,
    pub unconfirmed_deletions: usize,
    pub bytes_unconfirmed_deletions: u64,
    pub unconfirmed_moves: usize,
    pub bytes_unconfirmed_moves: u64,
}

impl RotateKindSummary {
    fn record_reader_visibility(&mut self, incomplete: bool, bytes: u64) {
        if incomplete {
            self.unlinks_with_unobserved_readers =
                self.unlinks_with_unobserved_readers.saturating_add(1);
            self.bytes_unlinked_with_unobserved_readers = self
                .bytes_unlinked_with_unobserved_readers
                .saturating_add(bytes);
        }
    }

    fn record_deletion(
        &mut self,
        logical_bytes: u64,
        allocated_bytes: Option<u64>,
        reader_inventory_incomplete: bool,
    ) {
        self.deleted = self.deleted.saturating_add(1);
        self.bytes_deleted = self.bytes_deleted.saturating_add(logical_bytes);
        if !reader_inventory_incomplete {
            self.bytes_reclaimed = self
                .bytes_reclaimed
                .saturating_add(allocated_bytes.unwrap_or(0));
        }
        self.record_reader_visibility(reader_inventory_incomplete, logical_bytes);
    }

    fn record_failure(&mut self, failure: &RotationFailure, bytes: u64) {
        if failure.deletion_completed {
            self.unconfirmed_deletions = self.unconfirmed_deletions.saturating_add(1);
            self.bytes_unconfirmed_deletions =
                self.bytes_unconfirmed_deletions.saturating_add(bytes);
            self.record_reader_visibility(failure.reader_inventory_incomplete, bytes);
        } else if failure.rename_completed {
            self.unconfirmed_moves = self.unconfirmed_moves.saturating_add(1);
            self.bytes_unconfirmed_moves = self.bytes_unconfirmed_moves.saturating_add(bytes);
        } else {
            self.kept = self.kept.saturating_add(1);
            self.bytes_kept = self.bytes_kept.saturating_add(bytes);
        }
    }
}

/// Resolve the rotation "keep count" — honors `AM_BACKUP_KEEP_COUNT` env
/// override; falls back to `DEFAULT_KEEP_PER_KIND`. Floor of `MIN_KEEP_PER_KIND`.
#[must_use]
pub fn resolved_keep_per_kind() -> usize {
    mcp_agent_mail_core::config::process_env_value("AM_BACKUP_KEEP_COUNT")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_KEEP_PER_KIND)
        .max(MIN_KEEP_PER_KIND)
}

/// Whether the operator opted back into legacy hard-delete rotation.
///
/// Read from `AM_BACKUP_ROTATION_DELETE`. This controls legacy incident
/// deletion. Periodic generations use a separate verified reclamation lane:
/// unset enables it, explicit false disables it.
///
/// Uses the same truthy vocabulary as `mcp_agent_mail_core`'s bool parsing.
#[must_use]
pub fn rotation_delete_opted_in() -> bool {
    mcp_agent_mail_core::config::process_env_value("AM_BACKUP_ROTATION_DELETE").is_some_and(|v| {
        matches!(
            v.trim().to_lowercase().as_str(),
            "1" | "true" | "t" | "yes" | "y"
        )
    })
}

/// Periodic snapshots reclaim superseded bytes by default.
///
/// An explicit false retains the operator's move-only policy; publication
/// admission then bounds further growth instead of silently ignoring that
/// policy.
#[must_use]
pub fn periodic_reclamation_enabled() -> bool {
    mcp_agent_mail_core::config::process_env_value("AM_BACKUP_ROTATION_DELETE")
        .is_none_or(|_| rotation_delete_opted_in())
}

#[derive(Debug)]
struct PeriodicBudgetExceeded(String);

impl std::fmt::Display for PeriodicBudgetExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PeriodicBudgetExceeded {}

/// Deferral does not establish that the complete inventory cannot reclaim
/// enough capacity, so it must never enter the repair-export allowance path.
#[derive(Debug)]
pub(crate) struct RotationWorkDeferred;

impl std::fmt::Display for RotationWorkDeferred {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "backup retention work deferred; no repair export was reserved; a later bounded pass will resume",
        )
    }
}

impl std::error::Error for RotationWorkDeferred {}

/// Only a complete inventory that exceeds policy may use the durable repair
/// allowance. I/O failures and ambiguous paths never authorize extra exports.
pub(crate) fn periodic_publication_budget_exhausted(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<PeriodicBudgetExceeded>())
}

/// Ordinary bounded retention deferral happened before any export started and
/// should retry on a short bounded cadence rather than escalating into
/// multi-hour export-failure backoff.
pub(crate) fn rotation_work_deferred(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<RotationWorkDeferred>())
}

fn is_periodic_backup(primary: &Path, name: &std::ffi::OsStr) -> bool {
    primary
        .file_name()
        .and_then(|database_name| {
            mcp_agent_mail_core::disk::classify_sqlite_recovery_candidate_name(database_name, name)
        })
        .is_some_and(|candidate| {
            matches!(
                candidate.kind(),
                mcp_agent_mail_core::disk::SqliteRecoveryCandidateKind::ProactiveBak
                    | mcp_agent_mail_core::disk::SqliteRecoveryCandidateKind::TimestampedBak
            )
        })
}

/// The database parent also contains live reservation temporary files. Their
/// atomic publication/removal is unrelated to backup inventory (GH#383).
/// Classify names before touching metadata, as publication admission does.
/// Genuine backup metadata failures remain incomplete inventory, including
/// ENOENT; historical transaction markers use their separate strict walker.
fn inspect_resident_backup_entry(
    database_name: &std::ffi::OsStr,
    entry: &fs::DirEntry,
) -> std::io::Result<Option<(BackupKind, fs::Metadata)>> {
    let Some(kind) = classify_backup_file(database_name, &entry.file_name()) else {
        return Ok(None);
    };
    // Archive-reconcile snapshots belong to the recovery reclaim planner.
    if kind == BackupKind::ArchiveReconcile {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(entry.path())?;
    Ok(metadata.file_type().is_file().then_some((kind, metadata)))
}

/// Whether a file of one backup kind occupies that kind's resident window and
/// can be evicted from it. Under periodic reclamation the manual-backup kind
/// counts only its strict periodic generations. Operator exports and WAL/SHM
/// backup copies stay where they are: the deletion guard refuses them on every
/// pass, and staging them would charge their bytes to the publication budget.
fn occupies_rotation_window(primary: &Path, path: &Path, periodic_reclaim: bool) -> bool {
    !periodic_reclaim
        || path
            .file_name()
            .is_some_and(|name| is_periodic_backup(primary, name))
}

/// Use the same recovery preference for keep-window selection and reclamation.
/// Generation timestamps and numeric collision suffixes take precedence over
/// copy-preserved mtimes and the directory that happens to contain an image.
fn backup_order_newest_first(
    primary: &Path,
    left: (&Path, SystemTime),
    right: (&Path, SystemTime),
) -> std::cmp::Ordering {
    let candidate = |path: &Path| {
        let database_name = primary.file_name()?;
        let name = path.file_name()?;
        ["", "-wal", "-shm"].into_iter().find_map(|sidecar| {
            let mut stem = database_name.to_os_string();
            stem.push(sidecar);
            mcp_agent_mail_core::disk::classify_sqlite_recovery_candidate_name(&stem, name)
        })
    };
    let left_candidate = candidate(left.0);
    let right_candidate = candidate(right.0);
    let generation = |name: Option<mcp_agent_mail_core::disk::SqliteRecoveryCandidateName>,
                      modified| {
        name.and_then(mcp_agent_mail_core::disk::SqliteRecoveryCandidateName::generation_micros)
            .unwrap_or_else(|| chrono::DateTime::<chrono::Utc>::from(modified).timestamp_micros())
    };
    let order = generation(right_candidate, right.1)
        .cmp(&generation(left_candidate, left.1))
        .then_with(|| right_candidate.is_some().cmp(&left_candidate.is_some()));
    let collision_order = match (left_candidate, right_candidate) {
        (Some(left_name), Some(right_name)) => {
            left_name.cmp_newest_first(left.1, right_name, right.1)
        }
        _ => std::cmp::Ordering::Equal,
    };
    order
        .then(collision_order)
        .then_with(|| left.0.cmp(right.0))
}

fn is_native_rotation_directory(name: &std::ffi::OsStr) -> bool {
    let Some(suffix) = name
        .to_str()
        .and_then(|name| name.strip_prefix("rotation-"))
    else {
        return false;
    };
    let Some(timestamp) = suffix.get(..16) else {
        return false;
    };
    if chrono::NaiveDateTime::parse_from_str(timestamp, "%Y%m%dT%H%M%SZ").is_err() {
        return false;
    }
    let tail = &suffix[16..];
    tail.is_empty()
        || tail.strip_prefix('-').is_some_and(|collision| {
            !collision.is_empty()
                && !collision.starts_with('0')
                && collision.bytes().all(|byte| byte.is_ascii_digit())
                && collision.parse::<u16>().is_ok()
        })
}

fn optional_regular_bytes(path: &Path) -> std::io::Result<u64> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(metadata.len()),
        Ok(_) => Err(std::io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

fn periodic_byte_budget(primary: &Path, keep: usize) -> std::io::Result<(u64, u64)> {
    let mut wal = primary.as_os_str().to_os_string();
    wal.push("-wal");
    let generation = optional_regular_bytes(primary)?
        .checked_add(optional_regular_bytes(Path::new(&wal))?)
        .ok_or_else(|| std::io::Error::other("periodic backup size overflow"))?;
    let slots = u64::try_from(keep.max(MIN_KEEP_PER_KIND).saturating_add(3))
        .map_err(|_| std::io::Error::other("periodic backup count overflow"))?;
    let limit = generation
        .checked_mul(slots)
        .ok_or_else(|| std::io::Error::other("periodic backup byte budget overflow"))?
        .max(PERIODIC_BYTES_FLOOR);
    Ok((generation, limit))
}

/// The one admission rule shared by the producer and health reporting.
const fn periodic_limit_reached(
    count: usize,
    bytes: u64,
    projected: u64,
    count_limit: usize,
    byte_limit: u64,
) -> bool {
    count >= count_limit || bytes.saturating_add(projected) > byte_limit
}

/// Publication admission and retention must use the same complete footprint.
/// A planned or refused eviction does not create capacity for the producer.
struct PeriodicPublicationBudget {
    count: usize,
    bytes: u64,
    projected: u64,
    count_limit: usize,
    byte_limit: u64,
}

impl PeriodicPublicationBudget {
    fn new(primary: &Path, keep: usize, images: &[PathBuf], bytes: u64) -> std::io::Result<Self> {
        let (projected, byte_limit) = periodic_byte_budget(primary, keep)?;
        bytes
            .checked_add(projected)
            .ok_or_else(|| std::io::Error::other("projected backup size overflow"))?;
        // Window + exact publication slot + an older verified pin + one
        // spare publication. Admission needs one unoccupied count slot.
        let count_limit = keep.max(MIN_KEEP_PER_KIND).saturating_add(3);
        let left_behind = other_generation_images(primary, images, count_limit);
        Ok(Self {
            count: images.len().saturating_sub(left_behind),
            bytes,
            projected,
            count_limit,
            byte_limit,
        })
    }

    const fn exhausted(&self) -> bool {
        periodic_limit_reached(
            self.count,
            self.bytes,
            self.projected,
            self.count_limit,
            self.byte_limit,
        )
    }

    /// Whether publication would stay refused with these images gone too.
    const fn exhausted_without(&self, images: usize, bytes: u64) -> bool {
        periodic_limit_reached(
            self.count.saturating_sub(images),
            self.bytes.saturating_sub(bytes),
            self.projected,
            self.count_limit,
            self.byte_limit,
        )
    }

    fn admit(&self) -> std::io::Result<()> {
        if self.exhausted() {
            return Err(std::io::Error::other(PeriodicBudgetExceeded(format!(
                "periodic backup retention budget exhausted ({} images, {} retained bytes, {} projected bytes, {}-byte limit); restore verified snapshot authority or reclaim retained backups before publishing more",
                self.count, self.bytes, self.projected, self.byte_limit
            ))));
        }
        Ok(())
    }

    #[cfg(unix)]
    const fn record_deletion(&mut self, bytes: u64) {
        self.count = self.count.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(bytes);
    }
}

/// How many images a rebuild of the database left behind. Retention can't prove
/// it may delete them and the producer never adds to them, so they count
/// towards the byte limit only; otherwise a few of them end automatic backups
/// for good (br-zrvju).
///
/// Identities are read only when the images would reach the limit, but then all
/// of them: a pass subtracts what it deletes, so an image wrongly counted as
/// this database's own costs a recent backup.
fn other_generation_images(primary: &Path, images: &[PathBuf], count_limit: usize) -> usize {
    if images.len() < count_limit {
        return 0;
    }
    let published = mcp_agent_mail_db::snapshot::SnapshotGeneration::read(
        &mcp_agent_mail_db::snapshot::snapshot_bak_path(primary),
    );
    images
        .iter()
        .filter(|image| published.differs_from(image))
        .count()
}

#[derive(Default)]
struct HistoricalBackups {
    eligible: Vec<(PathBuf, fs::Metadata)>,
    protected: RotateKindSummary,
    /// Every periodic image found, whether or not it may be reclaimed.
    periodic: Vec<PathBuf>,
    bytes: u64,
    failures: Vec<RotationFailure>,
    incomplete: bool,
}

impl HistoricalBackups {
    fn fail(&mut self, path: &Path, error: &std::io::Error) {
        self.incomplete = true;
        self.failures.push(RotationFailure::from_error(path, error));
    }

    /// Count one retained file. Only a dated image in an eligible rotation
    /// directory becomes a candidate; everything else is protected.
    fn account(&mut self, primary: &Path, path: PathBuf, metadata: fs::Metadata, eligible: bool) {
        self.bytes = self.bytes.saturating_add(metadata.len());
        let periodic = path
            .file_name()
            .is_some_and(|name| is_periodic_backup(primary, name));
        if periodic {
            self.periodic.push(path.clone());
        }
        let dated = primary
            .file_name()
            .zip(path.file_name())
            .and_then(|(database_name, name)| {
                mcp_agent_mail_core::disk::classify_sqlite_recovery_candidate_name(
                    database_name,
                    name,
                )
            })
            .is_some_and(|candidate| {
                candidate.kind()
                    == mcp_agent_mail_core::disk::SqliteRecoveryCandidateKind::TimestampedBak
            });
        if eligible && dated {
            self.eligible.push((path, metadata));
        } else {
            self.protected.kept = self.protected.kept.saturating_add(1);
            self.protected.bytes_kept = self.protected.bytes_kept.saturating_add(metadata.len());
        }
    }

    fn retained_eligible(&self) -> RotateKindSummary {
        RotateKindSummary {
            kept: self.eligible.len(),
            bytes_kept: self
                .eligible
                .iter()
                .fold(0_u64, |bytes, file| bytes.saturating_add(file.1.len())),
            ..Default::default()
        }
    }
}

/// Entries read inside a non-rotation batch (`am doctor reclaim` debris,
/// quarantined locks, corrupt-database evidence). They never yield candidates
/// and are read only for their retained bytes, so they get their own, larger
/// bound instead of exhausting the candidate inventory and refusing every
/// backup (#437). Still bounded, and an exhausted walk still fails closed.
const MAX_EVIDENCE_INVENTORY_ENTRIES: usize = 1 << 20;

/// Native rotation directories supply candidates, not deletion authority. The
/// snapshot guard must prove each candidate's mailbox lineage or exact byte
/// duplication. Recorded doctor/script operations retain undo/resume in full.
fn inspect_historical_backups(
    storage_root: &Path,
    primary: &Path,
    inventory_entries: usize,
) -> HistoricalBackups {
    let mut result = HistoricalBackups::default();
    let root = storage_root.join("doctor/reclaimable");
    for ancestor in [storage_root.join("doctor"), root.clone()] {
        match fs::symlink_metadata(&ancestor) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return result,
            Ok(_) => {
                result.fail(
                    &ancestor,
                    &std::io::Error::other("reclaimable ancestor is not a real directory"),
                );
                return result;
            }
            Err(error) => {
                result.fail(&ancestor, &error);
                return result;
            }
        }
    }
    // (directory, inside a native rotation directory, inside an evidence batch)
    let mut pending = vec![(root.clone(), false, false)];
    let mut visited = 0_usize;
    let mut visited_evidence = 0_usize;
    while let Some((directory, parent_eligible, evidence)) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                result.fail(&directory, &error);
                continue;
            }
        };
        let mut files = Vec::new();
        let mut directory_complete = true;
        for entry in entries {
            if evidence {
                visited_evidence = visited_evidence.saturating_add(1);
                if visited_evidence > MAX_EVIDENCE_INVENTORY_ENTRIES.max(inventory_entries) {
                    result.fail(
                        &directory,
                        &std::io::Error::other(
                            "reclaimable evidence inventory entry budget exhausted",
                        ),
                    );
                    return result;
                }
            } else {
                visited = visited.saturating_add(1);
                if visited > inventory_entries {
                    result.fail(
                        &directory,
                        &std::io::Error::other("reclaimable inventory entry budget exhausted"),
                    );
                    return result;
                }
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    directory_complete = false;
                    result.fail(&directory, &error);
                    continue;
                }
            };
            match fs::symlink_metadata(entry.path()) {
                // Evidence can never be a candidate, so it is counted as it
                // is read instead of holding a huge listing in memory.
                Ok(metadata) if evidence && metadata.file_type().is_dir() => {
                    pending.push((entry.path(), false, true));
                }
                Ok(metadata) if evidence => result.account(primary, entry.path(), metadata, false),
                Ok(metadata) => files.push((entry.path(), metadata)),
                Err(error) => {
                    directory_complete = false;
                    result.fail(&entry.path(), &error);
                }
            }
        }
        // A manifest, receipt, nested directory, or unknown marker can describe
        // an interrupted recovery. Never remove payloads from that transaction.
        let directory_eligible = parent_eligible
            && directory_complete
            && files.iter().all(|(path, metadata)| {
                metadata.file_type().is_file()
                    && primary.file_name().zip(path.file_name()).is_some_and(
                        |(database_name, name)| classify_backup_file(database_name, name).is_some(),
                    )
            });
        for (path, metadata) in files {
            if metadata.file_type().is_dir() {
                let native_rotation =
                    directory == root && path.file_name().is_some_and(is_native_rotation_directory);
                // A top-level batch that is not a rotation directory, and all
                // below it, holds evidence only.
                let child_evidence = directory == root && !native_rotation;
                pending.push((path, native_rotation, child_evidence));
                continue;
            }
            result.account(primary, path, metadata, directory_eligible);
        }
    }
    // Oldest first gives each bounded pass deterministic forward progress.
    result.eligible.sort_by(|left, right| left.0.cmp(&right.0));
    result
}

/// Drain empty native batches before the bounded payload inventory. Otherwise
/// a legacy backlog of empty directories can exhaust the inventory limit on
/// every pass and permanently prevent both cleanup and backup publication.
/// The same attempt budget is shared with the post-payload sweep so newly
/// emptied batches do not accumulate in a healthy long-running server.
#[cfg(unix)]
fn reclaim_empty_rotation_directories(
    storage_root: &Path,
    inventory_entries: usize,
    remaining: &mut usize,
    deadline: Option<Instant>,
    first_unit_admitted_at: &mut Option<Instant>,
    report: &mut RotateReport,
    mut admit: impl FnMut(Option<Instant>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let root = storage_root.join("doctor/reclaimable");
    for ancestor in [storage_root.join("doctor"), root.clone()] {
        match fs::symlink_metadata(&ancestor) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Ok(_) => {
                return Err(std::io::Error::other(
                    "reclaimable ancestor is not a real directory",
                ));
            }
            Err(error) => return Err(error),
        }
    }
    for entry in fs::read_dir(&root)?.take(inventory_entries) {
        if *remaining == 0 && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            // The lookahead is unfinished, not evidence that every remaining
            // directory is protected. Resume with a fresh attempt budget;
            // do not spend another turn's CPU proving that here.
            report.note_deadline();
            report.defer_work();
            break;
        }
        let entry = entry?;
        if !is_native_rotation_directory(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_dir() || fs::read_dir(&path)?.next().transpose()?.is_some() {
            continue;
        }
        // While time remains, look for another eligible batch rather than
        // infer deferred work from reaching the attempt cap alone. This also
        // finds a batch emptied by the intervening payload sweep.
        // No snapshot admission or deletion is attempted after this boundary.
        if *remaining == 0 {
            report.defer_work();
            break;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline)
            && first_unit_admitted_at.is_none()
        {
            report.note_deadline();
            report.defer_work();
            break;
        }
        admit(first_unit_admitted_at.take())?;
        *remaining -= 1;
        match mcp_agent_mail_db::recovery_retention::delete_empty_reclaim_directory(
            &path, &metadata,
        ) {
            Ok(()) => report.empty_directories_deleted += 1,
            Err(error) => {
                let failure = RotationFailure::from_error(&path, &error);
                let completed = failure.deletion_completed;
                report.record_failure(failure);
                if completed {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Stop the automatic producer when retention cannot make progress. The
/// Count and byte ceilings include resident images and old move-only staging.
/// The byte ceiling scales with the current DB and WAL, with a 512 MiB floor;
/// a shrunken mailbox cannot retain arbitrarily large historical images.
/// Explicit operator exports are unaffected. Never remove evidence merely
/// because verification failed or the operator disabled deletion.
pub(crate) fn admit_periodic_publication(
    storage_root: &Path,
    primary: &Path,
    keep: usize,
) -> std::io::Result<()> {
    periodic_publication_budget(storage_root, primary, keep, MAX_INVENTORY_ENTRIES)?.admit()
}

/// The automatic producer's retained footprint, computed exactly as
/// publication admission computes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeriodicBackupFootprint {
    /// Strict periodic images (`.bak` and `.bak.<timestamp>`), both beside
    /// the database and under `doctor/reclaimable/`. At the limit, images that
    /// a rebuild of the database left behind are not counted.
    pub images: usize,
    /// Every resident image plus every byte under `doctor/reclaimable/`.
    pub retained_bytes: u64,
    /// Size of the next publication (database plus WAL).
    pub projected_bytes: u64,
    pub image_limit: usize,
    pub byte_limit: u64,
}

impl PeriodicBackupFootprint {
    /// Whether the automatic producer refuses to publish another backup.
    #[must_use]
    pub const fn publication_refused(&self) -> bool {
        periodic_limit_reached(
            self.images,
            self.retained_bytes,
            self.projected_bytes,
            self.image_limit,
            self.byte_limit,
        )
    }
}

/// Read-only view of [`admit_periodic_publication`] for health reporting.
///
/// # Errors
/// Fails closed, like admission, when the inventory is incomplete.
pub fn periodic_backup_footprint(
    storage_root: &Path,
    primary: &Path,
    keep: usize,
) -> std::io::Result<PeriodicBackupFootprint> {
    let budget = periodic_publication_budget(storage_root, primary, keep, MAX_INVENTORY_ENTRIES)?;
    Ok(PeriodicBackupFootprint {
        images: budget.count,
        retained_bytes: budget.bytes,
        projected_bytes: budget.projected,
        image_limit: budget.count_limit,
        byte_limit: budget.byte_limit,
    })
}

fn periodic_publication_budget(
    storage_root: &Path,
    primary: &Path,
    keep: usize,
    inventory_entries: usize,
) -> std::io::Result<PeriodicPublicationBudget> {
    let mut images = Vec::new();
    let mut bytes = 0_u64;
    // Admission is fail-closed, unlike the best-effort health inventory:
    // never discard an unreadable directory entry and call it spare capacity.
    let database_parent = primary
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match fs::read_dir(database_parent) {
        Ok(entries) => {
            for (index, entry) in entries.enumerate() {
                if index >= inventory_entries {
                    return Err(std::io::Error::other(
                        "resident backup inventory entry budget exhausted",
                    ));
                }
                let entry = entry?;
                if is_periodic_backup(primary, &entry.file_name()) {
                    let metadata = fs::symlink_metadata(entry.path())?;
                    if !metadata.file_type().is_file() {
                        return Err(std::io::Error::other(
                            "periodic backup entry is not a regular file",
                        ));
                    }
                    images.push(entry.path());
                    bytes = bytes
                        .checked_add(metadata.len())
                        .ok_or_else(|| std::io::Error::other("retained backup size overflow"))?;
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let history = inspect_historical_backups(storage_root, primary, inventory_entries);
    if history.incomplete {
        return Err(std::io::Error::other(format!(
            "retained backup inventory unavailable; at least {} bytes retained: {}",
            bytes.saturating_add(history.bytes),
            history
                .failures
                .first()
                .map_or("incomplete inventory", |failure| failure.error.as_str()),
        )));
    }
    images.extend(history.periodic);
    bytes = bytes
        .checked_add(history.bytes)
        .ok_or_else(|| std::io::Error::other("retained backup size overflow"))?;
    PeriodicPublicationBudget::new(primary, keep, &images, bytes)
}

#[cfg(unix)]
struct ReclaimBudget {
    attempted: usize,
    bytes: u64,
    byte_limit: u64,
    publication: Option<PeriodicPublicationBudget>,
    deadline: Option<Instant>,
    deadline_reached: bool,
}

#[cfg(unix)]
impl ReclaimBudget {
    fn admit(&mut self, bytes: u64) -> bool {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.deadline_reached = true;
            // Pin admission is prerequisite work for a reclaim unit. If it
            // alone consumes the slice, allow one candidate to finish or a
            // large verified mailbox would never make progress. The caller
            // refuses already-spent slices before acquiring the pin.
            if self.attempted > 0 {
                return false;
            }
        }
        // Admit one oversized image so a large mailbox can still make progress.
        if self.attempted >= MAX_RECLAIM_FILES_PER_PASS
            || (self.attempted > 0 && self.bytes.saturating_add(bytes) > self.byte_limit)
        {
            return false;
        }
        self.attempted = self.attempted.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
        true
    }
}

#[cfg(unix)]
fn reclaim_periodic_file(
    primary: &Path,
    file: (&Path, &fs::Metadata),
    guard: &mcp_agent_mail_db::snapshot::SnapshotRetentionGuard,
    budget: &mut ReclaimBudget,
    summary: &mut RotateKindSummary,
    report: &mut RotateReport,
    historical: bool,
) -> bool {
    let (path, metadata) = file;
    // Candidate integrity, possible lineage-fallback hashing, and the pinned
    // replacement hash all consume work. The publication budget below still
    // counts each deleted payload exactly once.
    let verification_bytes = metadata
        .len()
        .saturating_mul(2)
        .saturating_add(guard.verified_source_size_bytes().unwrap_or(0));
    if !budget.admit(verification_bytes) {
        summary.kept = summary.kept.saturating_add(1);
        summary.bytes_kept = summary.bytes_kept.saturating_add(metadata.len());
        return false;
    }
    let result = if historical {
        revalidate_historical_directory(primary, path)
            .inspect_err(|_| report.admission_refused = true)
            .and_then(|()| guard.delete_superseded_historical_generation(primary, path, metadata))
    } else {
        guard.delete_superseded_generation(primary, path, metadata)
    };
    match result {
        Ok(bytes) => {
            summary.record_deletion(
                bytes.logical_bytes,
                bytes.allocated_bytes,
                bytes.reader_inventory_incomplete,
            );
            if let Some(publication) = budget.publication.as_mut() {
                publication.record_deletion(bytes.logical_bytes);
            }
        }
        Err(error) => {
            let failure = RotationFailure::from_error(path, &error);
            summary.record_failure(&failure, metadata.len());
            report.record_failure(failure);
        }
    }
    true
}

#[cfg(unix)]
struct PendingReclaim {
    path: PathBuf,
    metadata: fs::Metadata,
    historical: bool,
    /// Shorten the normal periodic window only while the complete footprint
    /// still prevents publication and removing the rest of the window would
    /// end that. The exact slot and verified pin never enter this queue, and
    /// failed deletions never satisfy this condition.
    within_window: bool,
}

/// Device, inode, length, and modification and change times of one file.
#[cfg(unix)]
type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

#[cfg(unix)]
fn file_stamp(metadata: &fs::Metadata) -> FileStamp {
    use std::os::unix::fs::MetadataExt as _;
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

/// Process-local progress through one mailbox's reclaim candidates.
///
/// Verifying a large pin can leave a pass time for one candidate. The pass then
/// defers the rest, so when every candidate is refused no single pass can tell
/// that nothing is left to try, and publication waits forever (br-zrvju). A
/// cycle ends once each candidate has been refused against the same pin, which
/// is what one unhurried pass would have found.
#[cfg(unix)]
#[derive(Default)]
struct ReclaimProgress {
    last_attempted: Option<(SystemTime, PathBuf)>,
    /// The verified replacement that these refusals were decided against.
    pin: Option<FileStamp>,
    /// Unchanged candidates refused so far in the current cycle.
    refused: BTreeMap<PathBuf, FileStamp>,
    /// Unchanged candidates refused in the last complete cycle. They are still
    /// retried in turn, but waiting for them is no longer unfinished work.
    settled: BTreeMap<PathBuf, FileStamp>,
}

#[cfg(unix)]
impl ReclaimProgress {
    /// A new pin, or a completed deletion, can change what a refusal meant.
    fn restart(&mut self) {
        self.refused.clear();
        self.settled.clear();
    }

    fn lists(refusals: &BTreeMap<PathBuf, FileStamp>, entry: &PendingReclaim) -> bool {
        refusals.get(&entry.path) == Some(&file_stamp(&entry.metadata))
    }

    fn refuse(&mut self, entry: &PendingReclaim) {
        self.refused
            .insert(entry.path.clone(), file_stamp(&entry.metadata));
    }
}

#[cfg(unix)]
fn reclaim_pending(
    primary: &Path,
    mut pending: Vec<PendingReclaim>,
    guard: &mcp_agent_mail_db::snapshot::SnapshotRetentionGuard,
    budget: &mut ReclaimBudget,
    report: &mut RotateReport,
) {
    // A bounded process-local cursor gives refused candidates and historical
    // files a fair turn. Restarting begins oldest-first again; the durable
    // publication quota/reservation still prevents extra copies after a crash.
    static PROGRESS: std::sync::OnceLock<std::sync::Mutex<BTreeMap<PathBuf, ReclaimProgress>>> =
        std::sync::OnceLock::new();
    let saved = PROGRESS.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
    // The caller's guard excludes another pass over this mailbox.
    let mut progress = saved
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(primary)
        .unwrap_or_default();
    let pin = guard
        .verified_source_path()
        .and_then(|path| fs::symlink_metadata(path).ok())
        .map(|metadata| file_stamp(&metadata));
    if progress.pin != pin {
        progress.restart();
        progress.pin = pin;
    }
    let modified =
        |entry: &PendingReclaim| entry.metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let oldest_first = |left: &PendingReclaim, right: &PendingReclaim| {
        backup_order_newest_first(
            primary,
            (&right.path, modified(right)),
            (&left.path, modified(left)),
        )
    };
    pending.sort_by(oldest_first);
    if let Some(cursor) = &progress.last_attempted {
        let start = pending.partition_point(|entry| {
            !backup_order_newest_first(
                primary,
                (&cursor.1, cursor.0),
                (&entry.path, modified(entry)),
            )
            .is_gt()
        });
        pending.rotate_left(start);
    }
    // Stable, so older entries keep the cursor's fair turn, and each has had its
    // try in this cycle before the first window image is considered. The window
    // needs no fair turn: its oldest untried image always goes first.
    let turn = |entry: &PendingReclaim| {
        (
            ReclaimProgress::lists(&progress.refused, entry),
            entry.within_window,
        )
    };
    pending.sort_by_key(turn);
    for group in pending.chunk_by_mut(|left, right| turn(left) == turn(right)) {
        if group.first().is_some_and(|entry| entry.within_window) {
            group.sort_by(oldest_first);
        }
    }
    let untried = pending.partition_point(|entry| !turn(entry).0);
    let (mut window_images, mut window_bytes) = pending[..untried]
        .iter()
        .filter(|entry| entry.within_window)
        .fold((0_usize, 0_u64), |(images, bytes), entry| {
            (
                images.saturating_add(1),
                bytes.saturating_add(entry.metadata.len()),
            )
        });
    let pinned_generation = guard
        .verified_source_path()
        .filter(|_| !pending.is_empty())
        .map(mcp_agent_mail_db::snapshot::SnapshotGeneration::read);
    let mut summary = RotateKindSummary::default();
    let mut stopped = report.admission_refused;
    let mut out_of_budget = false;
    let mut left_untried = false;
    let mut left_unsettled = false;
    for (index, entry) in pending.into_iter().enumerate() {
        // The budget has only confirmed deletions in it, so what a refusal left
        // behind, in this pass or earlier in this cycle, still counts against
        // the rest of the window.
        let keep_window = entry.within_window
            && budget.publication.as_ref().is_none_or(|publication| {
                !publication.exhausted()
                    || publication.exhausted_without(window_images, window_bytes)
            });
        if entry.within_window && index < untried {
            window_images = window_images.saturating_sub(1);
            window_bytes = window_bytes.saturating_sub(entry.metadata.len());
        }
        if stopped || keep_window {
            if !keep_window && !ReclaimProgress::lists(&progress.refused, &entry) {
                left_untried = true;
                left_unsettled |= !ReclaimProgress::lists(&progress.settled, &entry);
            }
            summary.kept = summary.kept.saturating_add(1);
            summary.bytes_kept = summary.bytes_kept.saturating_add(entry.metadata.len());
            continue;
        }
        // Lineage is refused for good, after a full verification. Reading the
        // identity first keeps these images from spending the pass's budget.
        if pinned_generation
            .as_ref()
            .is_some_and(|generation| generation.differs_from(&entry.path))
        {
            progress.refuse(&entry);
            summary.kept = summary.kept.saturating_add(1);
            summary.bytes_kept = summary.bytes_kept.saturating_add(entry.metadata.len());
            continue;
        }
        let removed_before = summary
            .deleted
            .saturating_add(summary.unconfirmed_deletions);
        if reclaim_periodic_file(
            primary,
            (&entry.path, &entry.metadata),
            guard,
            budget,
            &mut summary,
            report,
            entry.historical,
        ) {
            progress.last_attempted = Some((modified(&entry), entry.path.clone()));
            let removed = summary
                .deleted
                .saturating_add(summary.unconfirmed_deletions)
                > removed_before;
            if removed {
                progress.restart();
                report.window_images_deleted = report
                    .window_images_deleted
                    .saturating_add(usize::from(entry.within_window));
            } else {
                progress.refuse(&entry);
            }
        } else {
            // Do not skip an oversized candidate and keep advancing the
            // cursor through smaller files behind it. It needs to be first
            // on the next pass to use the oversized-file allowance.
            stopped = true;
            out_of_budget = true;
            if !ReclaimProgress::lists(&progress.refused, &entry) {
                left_untried = true;
                left_unsettled |= !ReclaimProgress::lists(&progress.settled, &entry);
            }
        }
        stopped |= report.admission_refused;
    }
    report.add_kind(BackupKind::ManualBackup.label(), &summary);
    if out_of_budget && left_unsettled {
        report.defer_work();
    }
    if !left_untried && !report.admission_refused {
        progress.settled = std::mem::take(&mut progress.refused);
    }
    let mut saved = saved
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if saved.len() >= 128 {
        saved.pop_first();
    }
    saved.insert(primary.to_path_buf(), progress);
}

#[cfg(unix)]
fn revalidate_historical_directory(primary: &Path, file: &Path) -> std::io::Result<()> {
    let parent = file
        .parent()
        .ok_or_else(|| std::io::Error::other("historical backup has no parent"))?;
    if !parent.file_name().is_some_and(is_native_rotation_directory) {
        return Err(std::io::Error::other(
            "historical backup is outside native rotation staging",
        ));
    }
    for (index, entry) in fs::read_dir(parent)?.enumerate() {
        if index >= MAX_INVENTORY_ENTRIES {
            return Err(std::io::Error::other(
                "historical directory revalidation entry budget exhausted",
            ));
        }
        let entry = entry?;
        if !fs::symlink_metadata(entry.path())?.file_type().is_file()
            || primary
                .file_name()
                .is_none_or(|name| classify_backup_file(name, &entry.file_name()).is_none())
        {
            return Err(std::io::Error::other(
                "historical directory acquired recovery markers or unknown material; transaction retained",
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
enum RotationParent<'a> {
    Exporter(&'a BackupParentAdmission),
    Retained(fs::File),
}

#[cfg(unix)]
impl RotationParent<'_> {
    const fn directory(&self) -> &fs::File {
        match self {
            Self::Exporter(admission) => admission.retained_parent(),
            Self::Retained(directory) => directory,
        }
    }
}

#[cfg(unix)]
fn acquire_rotation_parent(parent: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::MetadataExt as _;
    let before = fs::symlink_metadata(parent)?;
    if !before.file_type().is_dir() {
        return Err(std::io::Error::other(
            "backup parent is not a real directory",
        ));
    }
    let directory = fs::File::open(parent)?;
    fs2::FileExt::try_lock_exclusive(&directory)?;
    let retained = directory.metadata()?;
    let after = fs::symlink_metadata(parent)?;
    if !after.file_type().is_dir()
        || before.dev() != retained.dev()
        || before.ino() != retained.ino()
        || after.dev() != retained.dev()
        || after.ino() != retained.ino()
    {
        return Err(std::io::Error::other(
            "backup parent changed during rotation admission",
        ));
    }
    Ok(directory)
}

#[cfg(unix)]
fn acquire_snapshot_retention(
    primary: &Path,
    parent: &fs::File,
    deadline: Option<Instant>,
    first_unit_admitted_at: Option<Instant>,
) -> std::io::Result<mcp_agent_mail_db::snapshot::SnapshotRetentionGuard> {
    deadline.map_or_else(
        || mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire_for_parent(primary, parent),
        |deadline| first_unit_admitted_at.map_or_else(
            || mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire_for_parent_until(
                primary, parent, deadline,
            ),
            |admitted_at| {
                mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire_for_parent_finishing_turn(
                    primary, parent, admitted_at, deadline,
                )
            },
        ),
    )
}

#[cfg(any(unix, windows))]
fn record_snapshot_admission_error(report: &mut RotateReport, path: &Path, error: &std::io::Error) {
    #[cfg(unix)]
    if let Some(reason) =
        mcp_agent_mail_db::snapshot::SnapshotRetentionDeferred::from_io_error(error)
    {
        report.defer_work();
        if reason == mcp_agent_mail_db::snapshot::SnapshotRetentionDeferred::Deadline {
            report.note_deadline();
        }
        if reason == mcp_agent_mail_db::snapshot::SnapshotRetentionDeferred::InventoryChanged {
            report.inventory_incomplete = true;
            report.admission_refused = true;
            report
                .failures
                .push(RotationFailure::from_error(path, error));
        }
        return;
    }
    report.admission_refused = true;
    report
        .failures
        .push(RotationFailure::from_error(path, error));
}

// Preserve the existing non-Unix move contract. The stronger descriptor and
// directory-durability implementation is Unix-specific; no claim of equivalent
// Windows namespace protection is made by the shared report shape.
#[cfg(not(unix))]
#[derive(Debug)]
struct RotationQuarantine {
    path: PathBuf,
}

#[cfg(not(unix))]
impl RotationQuarantine {
    fn claim(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::create_dir(path)?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

/// Claim a unique quarantine and keep its directory authority for the whole
/// rotation. Unix creation walks ancestors without following user-controlled
/// symlinks and persists every newly created directory entry privately.
fn create_unique_quarantine_dir(parent: &Path, stem: &str) -> std::io::Result<RotationQuarantine> {
    for suffix in 0_u32..=u32::from(u16::MAX) {
        let directory_name = if suffix == 0 {
            stem.to_string()
        } else {
            format!("{stem}-{suffix}")
        };
        let candidate = parent.join(directory_name);
        match RotationQuarantine::claim(&candidate) {
            Ok(directory) => return Ok(directory),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "no unique rotation quarantine directory available under {}",
            parent.display()
        ),
    ))
}

/// On Unix, stage the inventoried inode through retained directory handles.
/// Unsupported or cross-device moves never use a copy-and-delete fallback.
fn stage_backup_noreplace(
    source: &Path,
    directory: &RotationQuarantine,
    inventoried: &fs::Metadata,
) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    {
        directory.stage_inventoried_file(source, inventoried)
    }
    #[cfg(not(unix))]
    {
        let _ = inventoried;
        let name = source.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "backup has no file name")
        })?;
        if !fs::symlink_metadata(source)?.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "rotation source is no longer a regular backup file",
            ));
        }
        for suffix in 0..MAX_QUARANTINE_LEAF_ATTEMPTS {
            let mut leaf = name.to_os_string();
            if suffix != 0 {
                leaf.push(format!(".{suffix}"));
            }
            let destination = directory.path().join(leaf);
            match mcp_agent_mail_db::pool::rename_noreplace_preserving_source(source, &destination)
            {
                Ok(()) => return Ok(destination),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "quarantine collision budget exhausted for {} under {}; source retained",
                source.display(),
                directory.path().display()
            ),
        ))
    }
}

/// Rotate backup files beside `database_path` and reclaim superseded periodic images.
///
/// Keeps `keep_per_kind` newest of each kind and stages the rest into
/// `<storage_root>/doctor/reclaimable/rotation-<UTC ts>[-<n>]/` for operator
/// reclaim. Unix periodic generations instead use verified deletion unless
/// explicitly disabled; historical rotation staging uses that same boundary.
/// Other kinds require `AM_BACKUP_ROTATION_DELETE` opt-in for deletion.
/// An external database parent is inventoried in place; quarantine remains
/// under the archive root. Cross-device staging reports a refusal without a
/// copy-and-delete fallback.
///
/// Non-backup files (live DB, Codex DB, projects/, search_index/, .git/,
/// etc.) are never touched. Rotation only applies to files classified as
/// backups. `storage.sqlite3.archive-reconcile-*` files are additionally
/// excluded even though they classify as backups — see the comment inside.
///
/// Unix staging verifies the original inventory, retains the claimed directory
/// across the batch, and distinguishes a refused operation from a completed
/// rename with unconfirmed durability. Both are recorded in `failures`.
/// Snapshot admission spans pin selection through the final eviction. Busy
/// readers/publishers refuse before quarantine creation. Changed metadata or
/// lock ownership stops further moves without losing earlier move accounting.
/// Explicit incident deletion uses the same verification and ownership
/// boundary as periodic deletion. Platforms without that boundary preserve
/// incident evidence; non-Unix staging retains its prior behavior.
pub fn rotate_storage_backups(
    storage_root: &Path,
    database_path: &Path,
    keep_per_kind: usize,
) -> std::io::Result<RotateReport> {
    rotate_storage_backups_with(
        storage_root,
        database_path,
        keep_per_kind,
        stage_backup_noreplace,
    )
}

/// A pass for a caller that cannot wait for a backlog.
///
/// At `budget` it defers remaining work to a later pass. A pin verification
/// already admitted may finish, followed by one complete reclaim operation
/// per work class; this cooperative bound allows progress on oversized images.
/// Inventory still completes for retained-byte accounting, but a budget spent
/// before pin admission cannot start new snapshot verification work.
pub fn rotate_storage_backups_within(
    storage_root: &Path,
    database_path: &Path,
    keep_per_kind: usize,
    budget: Duration,
) -> std::io::Result<RotateReport> {
    rotate_storage_backups_impl(
        storage_root,
        database_path,
        keep_per_kind,
        stage_backup_noreplace,
        None,
        RotationWorkBudget::strict(Instant::now().checked_add(budget)),
        |_| {},
    )
}

/// Background progress includes inventory in its first cooperative work unit.
/// A turn admitted before its original deadline may finish one pin candidate
/// and the existing first reclaim operation per class after slow inventory.
/// Later work still observes that same deadline. The caller charges the whole
/// elapsed turn, including any overrun, to its continuation rest schedule.
pub(crate) fn rotate_storage_backups_in_background(
    storage_root: &Path,
    database_path: &Path,
    keep_per_kind: usize,
    budget: Duration,
) -> std::io::Result<RotateReport> {
    rotate_storage_backups_impl(
        storage_root,
        database_path,
        keep_per_kind,
        stage_backup_noreplace,
        None,
        RotationWorkBudget::background(budget),
        |_| {},
    )
}

/// The automatic producer already owns the database-parent exporter lease.
/// Reacquiring a second flock would refuse our own admission. Use this entry
/// only inside that existing admitted producer/cleanup closure.
pub(crate) fn rotate_storage_backups_with_exporter_lease(
    storage_root: &Path,
    database_path: &Path,
    keep_per_kind: usize,
    admission: &BackupParentAdmission,
    budget: Duration,
) -> std::io::Result<RotateReport> {
    rotate_storage_backups_impl(
        storage_root,
        database_path,
        keep_per_kind,
        stage_backup_noreplace,
        Some(admission),
        RotationWorkBudget::background(budget),
        |_| {},
    )
}

fn rotate_storage_backups_with<F>(
    storage_root: &Path,
    database_path: &Path,
    keep_per_kind: usize,
    stage: F,
) -> std::io::Result<RotateReport>
where
    F: FnMut(&Path, &RotationQuarantine, &fs::Metadata) -> std::io::Result<PathBuf>,
{
    rotate_storage_backups_impl(
        storage_root,
        database_path,
        keep_per_kind,
        stage,
        None,
        RotationWorkBudget::strict(None),
        |_| {},
    )
}

fn rotate_storage_backups_impl<F, I>(
    storage_root: &Path,
    database_path: &Path,
    keep_per_kind: usize,
    mut stage: F,
    exporter_admission: Option<&BackupParentAdmission>,
    budget: RotationWorkBudget,
    mut before_inventory_entry: I,
) -> std::io::Result<RotateReport>
where
    F: FnMut(&Path, &RotationQuarantine, &fs::Metadata) -> std::io::Result<PathBuf>,
    I: FnMut(&fs::DirEntry),
{
    let deadline = budget.deadline;
    let first_unit_admitted_at = budget.admit_first_unit(Instant::now());
    #[cfg(unix)]
    let mut first_unit_admitted_at = first_unit_admitted_at;
    let keep = keep_per_kind.max(MIN_KEEP_PER_KIND);
    let delete_opted_in = rotation_delete_opted_in();
    if database_path.file_name().is_none() {
        return Ok(RotateReport::default());
    }
    // One working-directory snapshot prevents a process-wide chdir from
    // redirecting later inventory entries. Do not canonicalize away symlinks.
    let cwd = if storage_root.is_relative() || database_path.is_relative() {
        Some(std::env::current_dir()?)
    } else {
        None
    };
    let absolute = |path: &Path| {
        if path.is_relative() {
            cwd.as_ref()
                .map_or_else(|| path.to_path_buf(), |cwd| cwd.join(path))
        } else {
            path.to_path_buf()
        }
    };
    let storage_root = absolute(storage_root);
    let database_path = absolute(database_path);
    let snapshot_primary = database_path.as_path();
    let Some(database_name) = database_path.file_name() else {
        return Ok(RotateReport::default());
    };
    let database_parent = database_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let snapshot_metadata = mcp_agent_mail_db::snapshot::snapshot_meta_path(snapshot_primary);

    // Retain the exporter lease before inventory so a cooperating publication
    // cannot make byte accounting or source witnesses stale between the scan
    // and admission. On refusal, still collect the observable retained bytes.
    #[cfg(not(unix))]
    let _ = deadline;
    #[cfg(not(unix))]
    if let Some(admission) = exporter_admission {
        admission.revalidate_for(&database_path)?;
    }
    #[cfg(unix)]
    let parent_admission = exporter_admission.map_or_else(
        || acquire_rotation_parent(database_parent).map(RotationParent::Retained),
        |admission| {
            admission
                .revalidate_for(&database_path)
                .map(|()| RotationParent::Exporter(admission))
        },
    );
    let mut report = RotateReport::default();
    #[cfg(unix)]
    if exporter_admission.is_some()
        && let Err(error) = &parent_admission
    {
        report.admission_refused = true;
        report
            .failures
            .push(RotationFailure::from_error(database_parent, error));
    }
    #[cfg(unix)]
    let mut empty_directory_budget = budget.empty_directories;
    #[cfg(unix)]
    let mut early_snapshot_guard = None;
    #[cfg(unix)]
    if parent_admission.is_ok()
        && periodic_reclamation_enabled()
        && let Err(error) = reclaim_empty_rotation_directories(
            &storage_root,
            budget.inventory_entries,
            &mut empty_directory_budget,
            deadline,
            &mut first_unit_admitted_at,
            &mut report,
            |_| {
                if early_snapshot_guard.is_none() {
                    let parent = parent_admission
                        .as_ref()
                        .map_err(|error| std::io::Error::new(error.kind(), error.to_string()))?;
                    early_snapshot_guard = Some(
                        mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire_for_directory_cleanup(
                            snapshot_primary,
                            parent.directory(),
                        )?,
                    );
                }
                early_snapshot_guard
                    .as_ref()
                    .ok_or_else(|| std::io::Error::other("snapshot admission unavailable"))?
                    .revalidate()
            },
        )
    {
        record_snapshot_admission_error(
            &mut report,
            &storage_root.join("doctor/reclaimable"),
            &error,
        );
    }
    let mut history =
        inspect_historical_backups(&storage_root, &database_path, budget.inventory_entries);
    report.inventory_incomplete |= history.incomplete;
    report.admission_refused |= history.incomplete;
    report.failures.append(&mut history.failures);
    report.add_kind("protected_quarantine", &history.protected);
    let entries = match fs::read_dir(database_parent) {
        Ok(e) => e,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                report.inventory_incomplete = true;
                report.admission_refused = true;
                report
                    .failures
                    .push(RotationFailure::from_error(database_parent, &error));
            }
            report.add_kind(
                BackupKind::ManualBackup.label(),
                &history.retained_eligible(),
            );
            return Ok(report);
        }
    };

    // Retain the inventory's metadata, not only its size. Staging must not
    // silently adopt a different file subsequently placed at this pathname.
    let mut by_kind: BTreeMap<BackupKind, Vec<(PathBuf, SystemTime, fs::Metadata)>> =
        BTreeMap::new();
    for (index, entry) in entries.enumerate() {
        if index >= budget.inventory_entries {
            report.inventory_incomplete = true;
            report.admission_refused = true;
            report.failures.push(RotationFailure::from_error(
                database_parent,
                &std::io::Error::other("resident backup inventory entry budget exhausted"),
            ));
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report.inventory_incomplete = true;
                report.admission_refused = true;
                report
                    .failures
                    .push(RotationFailure::from_error(database_parent, &error));
                continue;
            }
        };
        before_inventory_entry(&entry);
        let (kind, meta) = match inspect_resident_backup_entry(database_name, &entry) {
            Ok(Some(backup)) => backup,
            Ok(None) => continue,
            Err(error) => {
                report.inventory_incomplete = true;
                report.admission_refused = true;
                report
                    .failures
                    .push(RotationFailure::from_error(&entry.path(), &error));
                continue;
            }
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        by_kind
            .entry(kind)
            .or_default()
            .push((entry.path(), mtime, meta));
    }

    // Inventory always completes for retained counts. Strict/cold-start calls
    // stop before new pin work after expiry. A background unit admitted at
    // entry includes this prerequisite inventory, otherwise a slow directory
    // scan could defer every continuation without ever checking one candidate.
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        report.note_deadline();
    }
    if report.deadline_reached() && first_unit_admitted_at.is_none() {
        report.defer_work();
    }
    // Inventory is only a hint: every move checks its retained file witness.
    // Acquire before choosing a pin, then retain admission for the whole pass.
    // Do not create control state for a missing/empty backup inventory or work
    // deferred by the deadline. Deferral is not an admission refusal.
    if report.inventory_incomplete || report.admission_refused || report.work_deferred() {
        // An unreadable entry may be the recovery record for a visible payload.
        // Preserve every known file and report lower bounds until the complete
        // namespace can be inspected; never infer absence from an I/O error.
        for (kind, files) in by_kind {
            report.add_kind(
                kind.label(),
                &RotateKindSummary {
                    kept: files.len(),
                    bytes_kept: files
                        .iter()
                        .fold(0_u64, |bytes, file| bytes.saturating_add(file.2.len())),
                    ..Default::default()
                },
            );
        }
        report.add_kind(
            BackupKind::ManualBackup.label(),
            &history.retained_eligible(),
        );
        return Ok(report);
    }
    if by_kind.is_empty() && history.eligible.is_empty() {
        return Ok(report);
    }

    #[cfg(unix)]
    let publication_budget = if periodic_reclamation_enabled() {
        let footprint = by_kind
            .get(&BackupKind::ManualBackup)
            .into_iter()
            .flatten()
            .filter(|(path, _, _)| {
                path.file_name()
                    .is_some_and(|name| is_periodic_backup(snapshot_primary, name))
            })
            .try_fold(
                (std::mem::take(&mut history.periodic), history.bytes),
                |(mut images, bytes), (path, _, metadata)| {
                    let bytes = bytes
                        .checked_add(metadata.len())
                        .ok_or_else(|| std::io::Error::other("retained backup size overflow"))?;
                    images.push(path.clone());
                    Ok::<_, std::io::Error>((images, bytes))
                },
            )
            .and_then(|(images, bytes)| {
                PeriodicPublicationBudget::new(snapshot_primary, keep, &images, bytes)
            });
        match footprint {
            Ok(budget) => Some(budget),
            Err(error) => {
                report.admission_refused = true;
                report
                    .failures
                    .push(RotationFailure::from_error(snapshot_primary, &error));
                None
            }
        }
    } else {
        None
    };

    // Native rotation staging is another location for periodic generations,
    // not a separate deletion policy. Rank these files with their resident
    // peers so raising KEEP_COUNT also protects already-parked images. Build
    // the publication budget above before merging: it already includes their
    // count and bytes. Recorded/interrupted recovery transactions stay in
    // history.protected and never displace the normal retention window.
    #[cfg(unix)]
    if periodic_reclamation_enabled() && !history.eligible.is_empty() {
        by_kind.entry(BackupKind::ManualBackup).or_default().extend(
            std::mem::take(&mut history.eligible)
                .into_iter()
                .map(|(path, metadata)| {
                    let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    (path, modified, metadata)
                }),
        );
    }

    // The guard runs retention after every automatic backup attempt, so on
    // every quick integrity cycle. Selecting the verified pin below re-hashes
    // the backup and runs a full integrity check on it, so a pass that cannot
    // evict anything stops here. Candidates exist only beyond a kind's
    // retention window or inside the periodic window while the publication
    // footprint is exhausted. The exact slot and
    // the pin only remove candidates, so this bound never skips real work.
    #[cfg(unix)]
    let window_may_shorten = publication_budget
        .as_ref()
        .is_some_and(PeriodicPublicationBudget::exhausted);
    #[cfg(not(unix))]
    let window_may_shorten = false;
    if !window_may_shorten
        && history.eligible.is_empty()
        && by_kind.iter().all(|(kind, files)| {
            let periodic_reclaim =
                *kind == BackupKind::ManualBackup && periodic_reclamation_enabled();
            files
                .iter()
                .filter(|(path, _, _)| {
                    occupies_rotation_window(snapshot_primary, path, periodic_reclaim)
                })
                .count()
                <= keep
        })
    {
        for (kind, files) in by_kind {
            let summary = RotateKindSummary {
                kept: files.len(),
                bytes_kept: files
                    .iter()
                    .fold(0_u64, |bytes, file| bytes.saturating_add(file.2.len())),
                ..Default::default()
            };
            report.add_kind(kind.label(), &summary);
        }
        return Ok(report);
    }

    #[cfg(unix)]
    let pin_admitted_at = first_unit_admitted_at.take();
    #[cfg(unix)]
    let snapshot_admission = parent_admission.and_then(|parent| {
        early_snapshot_guard
            .map_or_else(
                || {
                    acquire_snapshot_retention(
                        snapshot_primary,
                        parent.directory(),
                        deadline,
                        pin_admitted_at,
                    )
                },
                |guard| guard.verify_replacement(deadline, pin_admitted_at),
            )
            .map(|guard| (parent, guard))
    });
    #[cfg(windows)]
    let snapshot_admission =
        mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(snapshot_primary)
            .map(|guard| ((), guard));
    #[cfg(any(unix, windows))]
    let (_retained_parent, snapshot_guard) = match snapshot_admission {
        Ok(guard) => guard,
        Err(error) => {
            // Refusal is observable even when no bytes can be reclaimed. Do
            // not discard the inventory or imply all bytes disappeared.
            record_snapshot_admission_error(&mut report, snapshot_primary, &error);
            for (kind, files) in by_kind {
                let summary = RotateKindSummary {
                    kept: files.len(),
                    bytes_kept: files
                        .iter()
                        .fold(0_u64, |bytes, file| bytes.saturating_add(file.2.len())),
                    ..Default::default()
                };
                report.add_kind(kind.label(), &summary);
            }
            report.add_kind(
                BackupKind::ManualBackup.label(),
                &history.retained_eligible(),
            );
            return Ok(report);
        }
    };
    #[cfg(any(unix, windows))]
    let (snapshot_authority_occupied, pinned_verified_snapshot) = (
        snapshot_guard.metadata_occupied(),
        snapshot_guard.verified_source_path().map(Path::to_path_buf),
    );
    #[cfg(unix)]
    {
        report.completed_pin_search_without_match = snapshot_guard.completed_search_without_pin();
    }
    #[cfg(not(any(unix, windows)))]
    let snapshot_authority_occupied = match fs::symlink_metadata(&snapshot_metadata) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    };
    #[cfg(not(any(unix, windows)))]
    let pinned_verified_snapshot = snapshot_authority_occupied
        .then(|| mcp_agent_mail_db::snapshot::verified_snapshot_source_path(snapshot_primary))
        .flatten();

    #[cfg(unix)]
    let mut reclaim_budget = ReclaimBudget {
        attempted: 0,
        bytes: 0,
        byte_limit: optional_regular_bytes(snapshot_primary)
            .unwrap_or(0)
            .max(PERIODIC_BYTES_FLOOR),
        publication: publication_budget,
        deadline,
        deadline_reached: false,
    };
    // Incident verification has its own bounded work allowance. Repeatedly
    // refused incident evidence must not starve the periodic backup queue.
    #[cfg(unix)]
    let mut incident_reclaim_budget = ReclaimBudget {
        attempted: 0,
        bytes: 0,
        byte_limit: reclaim_budget.byte_limit,
        publication: None,
        deadline,
        deadline_reached: false,
    };
    #[cfg(unix)]
    let mut pending_reclaims = Vec::new();

    // Quarantine directory for this rotation pass. Created lazily on the
    // first staged file so a no-op rotation leaves no empty directories.
    let quarantine_parent = storage_root.join("doctor").join("reclaimable");
    let quarantine_stem = format!("rotation-{}", chrono::Utc::now().format("%Y%m%dT%H%M%SZ"));
    let mut quarantine_dir = None;

    for (kind, mut files) in by_kind {
        let periodic_reclaim = kind == BackupKind::ManualBackup && periodic_reclamation_enabled();
        if pinned_verified_snapshot.is_none()
            && ((kind == BackupKind::ManualBackup
                && (snapshot_authority_occupied || periodic_reclaim))
                || (delete_opted_in && files.len() > keep))
        {
            // Without a pin these deletions cannot possibly succeed. Retain
            // them in one accounting pass, rather than endlessly exhausting
            // a verification budget and masking the bounded repair allowance.
            // Move-only incident staging without metadata remains unchanged.
            let summary = RotateKindSummary {
                kept: files.len(),
                bytes_kept: files
                    .iter()
                    .fold(0_u64, |bytes, file| bytes.saturating_add(file.2.len())),
                ..Default::default()
            };
            warn!(
                kind = kind.label(),
                metadata = %snapshot_metadata.display(),
                kept = files.len(),
                "no authoritative verified backup generation can be resolved; backup generations retained"
            );
            report.add_kind(kind.label(), &summary);
            report.failures.push(RotationFailure::from_error(
                &snapshot_metadata,
                &std::io::Error::other(
                    "snapshot authority is unresolved; backup generations retained",
                ),
            ));
            continue;
        }
        // Published backup generations outrank copy-preserved mtimes. Other
        // debris uses mtime; raw paths make ties deterministic.
        files.sort_by(|left, right| {
            backup_order_newest_first(snapshot_primary, (&left.0, left.1), (&right.0, right.1))
        });
        let publication_slot = mcp_agent_mail_db::snapshot::snapshot_bak_path(snapshot_primary);
        let mut to_evict = Vec::new();
        let mut summary = RotateKindSummary::default();
        let mut window_index = 0_usize;
        // Partition and account once. Looking up every retained file in the
        // whole eviction list made a large backlog quadratic (GH#383).
        for file @ (path, _, metadata) in &files {
            let occupies = occupies_rotation_window(snapshot_primary, path, periodic_reclaim);
            let within_window = window_index < keep;
            window_index += usize::from(occupies);
            let is_pinned = kind == BackupKind::ManualBackup
                && pinned_verified_snapshot.as_ref().is_some_and(|pinned| {
                    fs::canonicalize(path)
                        .is_ok_and(|canonical| canonical.as_path() == pinned.as_path())
                });
            if !occupies
                || path == &publication_slot
                || is_pinned
                || (within_window && !periodic_reclaim)
            {
                summary.kept = summary.kept.saturating_add(1);
                summary.bytes_kept = summary.bytes_kept.saturating_add(metadata.len());
            } else {
                to_evict.push((file, within_window));
            }
        }
        for ((path, _mtime, metadata), within_window) in to_evict {
            #[cfg(not(unix))]
            let _ = within_window;
            let size = metadata.len();
            if report.admission_refused {
                summary.kept = summary.kept.saturating_add(1);
                summary.bytes_kept = summary.bytes_kept.saturating_add(size);
                continue;
            }
            #[cfg(unix)]
            if kind == BackupKind::ManualBackup && periodic_reclamation_enabled() {
                pending_reclaims.push(PendingReclaim {
                    path: path.clone(),
                    metadata: metadata.clone(),
                    // Merged native history must still revalidate its whole
                    // transaction directory immediately before deletion.
                    historical: path.parent() != Some(database_parent),
                    within_window,
                });
                continue;
            }
            #[cfg(not(unix))]
            if kind == BackupKind::ManualBackup && periodic_reclamation_enabled() {
                // No descriptor-bound deletion contract on this platform.
                // Publication admission still prevents indefinite growth.
                summary.kept += 1;
                summary.bytes_kept = summary.bytes_kept.saturating_add(size);
                continue;
            }
            #[cfg(unix)]
            {
                let work_bytes = if delete_opted_in {
                    size.saturating_mul(2)
                        .saturating_add(snapshot_guard.verified_source_size_bytes().unwrap_or(0))
                } else {
                    size
                };
                if !incident_reclaim_budget.admit(work_bytes) {
                    report.defer_work();
                    summary.kept += 1;
                    summary.bytes_kept = summary.bytes_kept.saturating_add(size);
                    continue;
                }
            }
            // Only admitted work pays for repeated authority validation.
            // Periodic deletion has the same check inside its boundary.
            #[cfg(any(unix, windows))]
            if let Err(error) = snapshot_guard.revalidate() {
                report.admission_refused = true;
                let failure = RotationFailure::from_error(path, &error);
                summary.record_failure(&failure, size);
                report.record_failure(failure);
                continue;
            }
            if delete_opted_in {
                #[cfg(unix)]
                let deletion = snapshot_guard
                    .delete_superseded_incident_generation(snapshot_primary, path, metadata)
                    .map(|bytes| {
                        (
                            bytes.logical_bytes,
                            bytes.allocated_bytes,
                            bytes.reader_inventory_incomplete,
                        )
                    });
                #[cfg(not(unix))]
                let deletion: std::io::Result<(u64, Option<u64>, bool)> = Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "verified descriptor-bound incident reclamation is unavailable",
                ));
                match deletion {
                    Ok((logical_bytes, allocated_bytes, reader_inventory_incomplete)) => {
                        debug!(kind = kind.label(), path = %path.display(), logical_bytes, "deleted verified rotated backup (explicit opt-in)");
                        summary.record_deletion(
                            logical_bytes,
                            allocated_bytes,
                            reader_inventory_incomplete,
                        );
                    }
                    Err(err) => {
                        warn!(
                            kind = kind.label(),
                            path = %path.display(),
                            %err,
                            "incident reclamation refused or durability unconfirmed"
                        );
                        let failure = RotationFailure::from_error(path, &err);
                        summary.record_failure(&failure, size);
                        report.record_failure(failure);
                    }
                }
                continue;
            }

            // Default: quarantine instead of delete (RULE 1). Keep the same
            // claimed directory handle across every kind and every artifact.
            if quarantine_dir.is_none() {
                match create_unique_quarantine_dir(&quarantine_parent, &quarantine_stem) {
                    Ok(directory) => quarantine_dir = Some(directory),
                    Err(err) => {
                        warn!(
                            parent = %quarantine_parent.display(),
                            %err,
                            "failed to claim a rotation quarantine; no backup was moved"
                        );
                        let failure = RotationFailure::from_error(path, &err);
                        summary.record_failure(&failure, size);
                        report.record_failure(failure);
                        continue;
                    }
                }
            }
            let Some(directory) = quarantine_dir.as_ref() else {
                let error = std::io::Error::other("rotation quarantine directory unavailable");
                let failure = RotationFailure::from_error(path, &error);
                summary.record_failure(&failure, size);
                report.record_failure(failure);
                continue;
            };
            match stage(path, directory, metadata) {
                Ok(dest) => {
                    #[cfg(any(unix, windows))]
                    if let Err(error) = snapshot_guard.revalidate() {
                        let failure = RotationFailure {
                            source: path.clone(),
                            rename_completed: true,
                            deletion_completed: false,
                            reader_inventory_incomplete: false,
                            requested_destination: Some(dest),
                            error: format!(
                                "backup moved but snapshot authority changed: {error}; evidence retained, do not retry"
                            ),
                        };
                        summary.record_failure(&failure, size);
                        report.record_failure(failure);
                        continue;
                    }
                    debug!(kind = kind.label(), path = %path.display(), dest = %dest.display(), size, "staged rotated backup into quarantine");
                    summary.staged += 1;
                    summary.bytes_staged = summary.bytes_staged.saturating_add(size);
                }
                Err(err) => {
                    let failure = RotationFailure::from_error(path, &err);
                    if failure.rename_completed {
                        warn!(
                            kind = kind.label(),
                            path = %path.display(),
                            requested_destination = ?failure.requested_destination,
                            %err,
                            "backup rename completed but durability or namespace is unconfirmed; evidence retained, no rollback or retry"
                        );
                    } else {
                        warn!(
                            kind = kind.label(),
                            path = %path.display(),
                            directory = %directory.path().display(),
                            %err,
                            "rotation refused to stage this backup; no move performed by this attempt"
                        );
                    }
                    summary.record_failure(&failure, size);
                    report.record_failure(failure);
                }
            }
        }

        report.add_kind(kind.label(), &summary);
    }

    // Move-only policy and unsupported platforms retain native history;
    // eligible Unix periodic images already joined the shared window above.
    report.add_kind(
        BackupKind::ManualBackup.label(),
        &history.retained_eligible(),
    );
    #[cfg(unix)]
    reclaim_pending(
        snapshot_primary,
        pending_reclaims,
        &snapshot_guard,
        &mut reclaim_budget,
        &mut report,
    );
    #[cfg(unix)]
    {
        if reclaim_budget.deadline_reached || incident_reclaim_budget.deadline_reached {
            report.note_deadline();
        }
    }
    #[cfg(unix)]
    if !report.admission_refused
        && periodic_reclamation_enabled()
        && let Err(error) = reclaim_empty_rotation_directories(
            &storage_root,
            budget.inventory_entries,
            &mut empty_directory_budget,
            deadline,
            &mut first_unit_admitted_at,
            &mut report,
            |_| snapshot_guard.revalidate(),
        )
    {
        report.admission_refused = true;
        report.failures.push(RotationFailure::from_error(
            &storage_root.join("doctor/reclaimable"),
            &error,
        ));
    }
    #[cfg(any(unix, windows))]
    if !report.admission_refused
        && let Err(error) = snapshot_guard.revalidate()
    {
        report.admission_refused = true;
        report
            .failures
            .push(RotationFailure::from_error(snapshot_primary, &error));
    }

    if report.evicted() > 0
        || report.empty_directories_deleted > 0
        || report.unconfirmed_moves > 0
        || report.deadline_reached()
        || report.work_deferred()
        || !report.failures.is_empty()
    {
        info!(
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
            inventory_incomplete = report.inventory_incomplete,
            admission_refused = report.admission_refused,
            work_deferred = report.work_deferred(),
            deadline_reached = report.deadline_reached(),
            failures = report.failures.len(),
            unconfirmed_deletions = report.unconfirmed_deletions,
            bytes_unconfirmed_deletions = report.bytes_unconfirmed_deletions,
            unconfirmed_moves = report.unconfirmed_moves,
            bytes_unconfirmed_moves = report.bytes_unconfirmed_moves,
            "rotated storage backups"
        );
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_fixture_directory(path: impl AsRef<Path>) {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(path).unwrap();
    }

    #[cfg(unix)]
    fn verified_mailbox(root: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        let primary = root.join("storage.sqlite3");
        let conn =
            mcp_agent_mail_db::CanonicalDbConn::open_file(primary.to_str().unwrap()).unwrap();
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .unwrap();
        conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
            .unwrap();
        drop(conn);
        fs::set_permissions(&primary, fs::Permissions::from_mode(0o600)).unwrap();
        fs::copy(
            &primary,
            mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary),
        )
        .unwrap();
        mcp_agent_mail_db::snapshot::record_snapshot_metadata(&primary, 2_000_000_000_000_000)
            .unwrap();
        primary
    }

    #[cfg(unix)]
    fn names_on_disk(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = walkdir::WalkDir::new(root)
            .min_depth(1)
            .into_iter()
            .map(|entry| {
                let entry = entry.unwrap();
                entry
                    .path()
                    .strip_prefix(root)
                    .unwrap()
                    .display()
                    .to_string()
            })
            .filter(|name| Path::new(name).extension().is_none_or(|ext| ext != "lock"))
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    fn mailbox_with_backlog(root: &Path) -> PathBuf {
        let primary = verified_mailbox(root);
        for day in 1..=9 {
            fs::copy(
                &primary,
                root.join(format!("storage.sqlite3.bak.2000010{day}_000000")),
            )
            .unwrap();
        }
        primary
    }

    #[cfg(unix)]
    #[test]
    fn disappearing_reservation_temp_does_not_refuse_backup_inventory() {
        let tmp = TempDir::new().unwrap();
        let primary = mailbox_with_backlog(tmp.path());
        let live = fs::read(&primary).unwrap();
        let temporary = tmp.path().join(".am-active-reservation-race");
        let published = tmp.path().join("published-reservation");
        fs::write(&temporary, b"atomic reservation publication").unwrap();
        let mut raced = false;
        let report = rotate_storage_backups_impl(
            tmp.path(),
            &primary,
            3,
            stage_backup_noreplace,
            None,
            RotationWorkBudget::strict(None),
            |entry| {
                if entry.path() == temporary {
                    // A real DirEntry has been returned, but its old name no
                    // longer exists when the production inventory sees it.
                    fs::rename(&temporary, &published).unwrap();
                    raced = true;
                }
            },
        )
        .unwrap();
        assert!(raced);
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(!report.inventory_incomplete);
        assert!(!report.admission_refused);
        assert_eq!((report.deleted, report.kept), (7, 3));
        assert_eq!(
            fs::read(&published).unwrap(),
            b"atomic reservation publication"
        );
        assert_eq!(fs::read(&primary).unwrap(), live);
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn disappearing_backup_candidate_keeps_inventory_incomplete() {
        let tmp = TempDir::new().unwrap();
        let primary = mailbox_with_backlog(tmp.path());
        let candidate = tmp.path().join("storage.sqlite3.bak.20000101_000000");
        let preserved = tmp.path().join("preserved-outside-inventory");
        let live = fs::read(&primary).unwrap();
        let mut raced = false;
        let report = rotate_storage_backups_impl(
            tmp.path(),
            &primary,
            3,
            stage_backup_noreplace,
            None,
            RotationWorkBudget::strict(None),
            |entry| {
                if entry.path() == candidate {
                    fs::rename(&candidate, &preserved).unwrap();
                    raced = true;
                }
            },
        )
        .unwrap();
        assert!(raced);
        assert!(report.inventory_incomplete);
        assert!(report.admission_refused);
        assert_eq!((report.deleted, report.staged, report.kept), (0, 0, 9));
        assert_eq!(report.bytes_reclaimed, 0);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].source, candidate);
        assert!(!report.failures[0].deletion_completed);
        assert_eq!(fs::read(&preserved).unwrap(), live);
        assert_eq!(fs::read(&primary).unwrap(), live);
    }

    #[cfg(unix)]
    #[test]
    fn temporary_looking_historical_markers_still_protect_the_transaction() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let directory = tmp
            .path()
            .join("doctor/reclaimable/rotation-20000101T000000Z");
        create_fixture_directory(&directory);
        let image = directory.join("storage.sqlite3.bak.20000101_000000");
        fs::copy(&primary, &image).unwrap();
        let marker = directory.join(".am-active-reservation-interrupted");
        fs::write(&marker, b"unknown transaction evidence").unwrap();
        let report = rotate_storage_backups(tmp.path(), &primary, 1).unwrap();
        assert_eq!(report.deleted, 0);
        assert_eq!(report.per_kind["protected_quarantine"].kept, 2);
        assert_eq!(fs::read(&image).unwrap(), fs::read(&primary).unwrap());
        assert_eq!(fs::read(&marker).unwrap(), b"unknown transaction evidence");
    }

    #[cfg(unix)]
    #[test]
    fn two_hundred_twelve_mixed_images_drain_across_bounded_passes() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let live = fs::read(&primary).unwrap();
        let history = tmp
            .path()
            .join("doctor/reclaimable/rotation-20000101T000000Z");
        let interrupted = tmp
            .path()
            .join("doctor/reclaimable/rotation-20000102T000000Z");
        create_fixture_directory(&history);
        create_fixture_directory(&interrupted);
        let marker = interrupted.join("manifest.json");
        fs::write(&marker, b"interrupted reclamation evidence").unwrap();
        let mut images = Vec::new();
        for index in 1..=211 {
            let parent = if index == 211 {
                &interrupted
            } else if index % 2 == 0 {
                &history
            } else {
                tmp.path()
            };
            let path = parent.join(format!(
                "storage.sqlite3.bak.200001{:02}_{:02}0000",
                index / 24 + 1,
                index % 24
            ));
            fs::copy(&primary, &path).unwrap();
            images.push(path);
        }
        assert_eq!(
            periodic_backup_footprint(tmp.path(), &primary, 3)
                .unwrap()
                .images,
            212
        );
        let first = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
        assert!(first.failures.is_empty(), "{first:?}");
        assert!(first.work_deferred());
        assert!(!first.admission_refused);
        assert_eq!(first.deleted, MAX_RECLAIM_FILES_PER_PASS);
        assert_eq!(
            periodic_backup_footprint(tmp.path(), &primary, 3)
                .unwrap()
                .images,
            212 - first.deleted
        );
        let next = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
        assert!(next.failures.is_empty(), "{next:?}");
        assert!(!next.work_deferred());
        assert_eq!(first.deleted + next.deleted, 208);
        let footprint = periodic_backup_footprint(tmp.path(), &primary, 3).unwrap();
        assert_eq!(footprint.images, 4);
        assert!(!footprint.publication_refused());
        assert_eq!(next.bytes_retained(), footprint.retained_bytes);
        for (offset, path) in images.iter().enumerate() {
            if offset >= 208 {
                assert_eq!(fs::read(path).unwrap(), live);
            } else {
                assert!(!path.exists(), "{}", path.display());
            }
        }
        assert_eq!(
            fs::read(&marker).unwrap(),
            b"interrupted reclamation evidence"
        );
        assert_eq!(fs::read(&primary).unwrap(), live);
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    #[cfg(unix)]
    fn mailbox_with_mixed_periodic_history(root: &Path) -> (PathBuf, Vec<(usize, PathBuf)>) {
        let primary = verified_mailbox(root);
        let history = root.join("doctor/reclaimable/rotation-19991231T235959Z");
        create_fixture_directory(&history);
        let images = (1..=12)
            .map(|day| {
                let parent = if [2, 4, 6, 8].contains(&day) {
                    root
                } else {
                    history.as_path()
                };
                let path = parent.join(format!("storage.sqlite3.bak.200001{day:02}_000000"));
                fs::copy(&primary, &path).unwrap();
                (day, path)
            })
            .collect();
        (primary, images)
    }

    #[cfg(unix)]
    #[test]
    fn exporter_cleanup_cannot_adopt_a_replaced_database_parent() {
        let tree = |root: &Path| {
            walkdir::WalkDir::new(root)
                .min_depth(1)
                .into_iter()
                .map(|entry| {
                    let entry = entry.unwrap();
                    let path = entry.path().strip_prefix(root).unwrap().to_path_buf();
                    let bytes = entry
                        .file_type()
                        .is_file()
                        .then(|| fs::read(entry.path()).unwrap());
                    (path, bytes)
                })
                .collect::<BTreeMap<_, _>>()
        };
        for has_empty_directory in [false, true] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let active = root.join("active");
            let replacement = root.join("replacement");
            let displaced = root.join("displaced");
            fs::create_dir(&active).unwrap();
            // Build the replacement at its eventual configured spelling so
            // its metadata is genuinely valid there. Foreign-path metadata
            // would mask the old lease bug by refusing selection on its own.
            let primary = mailbox_with_backlog(&active);
            fs::write(active.join("parent-sentinel"), b"replacement parent").unwrap();
            let empty = active.join("doctor/reclaimable/rotation-19991231T235959Z");
            if has_empty_directory {
                fs::create_dir_all(&empty).unwrap();
            }
            let replacement_before = tree(&active);
            fs::rename(&active, &replacement).unwrap();
            fs::create_dir(&active).unwrap();
            assert_eq!(mailbox_with_backlog(&active), primary);
            fs::write(active.join("parent-sentinel"), b"admitted parent").unwrap();
            if has_empty_directory {
                fs::create_dir_all(&empty).unwrap();
            }
            mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("AM_BACKUP_ROTATION_DELETE", "1")],
                || {
                    crate::integrity_guard::with_backup_parent_admission(&primary, |admission| {
                        let admission = admission.unwrap();
                        fs::rename(&active, &displaced).unwrap();
                        fs::rename(&replacement, &active).unwrap();
                        let refused = rotate_storage_backups_with_exporter_lease(
                            &active,
                            &primary,
                            3,
                            admission,
                            Duration::from_secs(3600),
                        )
                        .unwrap();
                        assert!(refused.admission_refused, "{refused:?}");
                        assert_eq!(refused.deleted, 0);
                        assert_eq!(refused.empty_directories_deleted, 0);
                        assert_eq!(refused.kept, 10);
                        assert_eq!(tree(&active), replacement_before);

                        fs::rename(&active, &replacement).unwrap();
                        fs::rename(&displaced, &active).unwrap();
                        let resumed = rotate_storage_backups_with_exporter_lease(
                            &active,
                            &primary,
                            3,
                            admission,
                            Duration::from_secs(3600),
                        )
                        .unwrap();
                        assert!(!resumed.admission_refused, "{resumed:?}");
                        assert_eq!(resumed.deleted, 7, "{resumed:?}");
                        assert_eq!(
                            resumed.empty_directories_deleted,
                            usize::from(has_empty_directory)
                        );
                        assert_eq!(resumed.kept, 3);
                        Ok(())
                    })
                    .unwrap();
                },
            );
            assert_eq!(tree(&replacement), replacement_before);
            assert_eq!(
                fs::read(active.join("parent-sentinel")).unwrap(),
                b"admitted parent"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn periodic_retention_keep_count_includes_native_history() {
        // GH#373: five root images (including the publication slot), eight
        // parked images, and keep=300 must retain all thirteen. A parked
        // pathname alone is not evidence that the current keep window expired.
        let tmp = TempDir::new().unwrap();
        let (primary, images) = mailbox_with_mixed_periodic_history(tmp.path());
        let live = fs::read(&primary).unwrap();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(&[], || {
            for _ in 0..2 {
                let report = rotate_storage_backups(tmp.path(), &primary, 300).unwrap();
                assert!(report.failures.is_empty(), "{:?}", report.failures);
                assert!(!report.admission_refused);
                assert_eq!(report.deleted, 0);
                assert_eq!(report.staged, 0);
                assert_eq!(report.kept, 13);
                assert_eq!(
                    report.bytes_retained(),
                    13 * u64::try_from(live.len()).unwrap()
                );
                assert_eq!(report.window_images_deleted, 0);
                assert_eq!(
                    periodic_backup_footprint(tmp.path(), &primary, 300)
                        .unwrap()
                        .images,
                    13
                );
                for (_, path) in &images {
                    assert_eq!(fs::read(path).unwrap(), live);
                }
            }
        });
        assert_eq!(fs::read(&primary).unwrap(), live);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn periodic_retention_reports_opaque_reader_inventory() {
        use std::io::{BufRead as _, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::{fs::MetadataExt as _, process::CommandExt as _};
        use std::process::{Command, Stdio};

        struct OpaqueReader(std::process::Child);
        impl Drop for OpaqueReader {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        // A privileged caller can inspect a nondumpable peer. Exercise the
        // actual ordinary-user path, retaining this exact ELF across setuid.
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let capabilities = status
            .lines()
            .find_map(|line| line.strip_prefix("CapEff:"))
            .map(|value| u64::from_str_radix(value.trim(), 16).unwrap())
            .unwrap();
        if fs::metadata("/proc/self").unwrap().uid() == 0 && capabilities != 0 {
            let executable = fs::File::open("/proc/self/exe").unwrap();
            let name = std::thread::current().name().unwrap().to_owned();
            let output = Command::new(format!("/proc/self/fd/{}", executable.as_raw_fd()))
                .args(["--exact", &name, "--nocapture"])
                .uid(65_534)
                .gid(65_534)
                .env("TMPDIR", "/tmp")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
            return;
        }

        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let old = tmp.path().join("storage.sqlite3.bak.20000101_000000");
        fs::copy(&primary, &old).unwrap();
        let original = fs::read(&old).unwrap();
        let program = tmp.path().join("opaque_reader.py");
        fs::write(
            &program,
            "import ctypes,sys\nf=open(sys.argv[1],'rb')\ndata=f.read()\nf.seek(0)\nassert ctypes.CDLL(None,use_errno=True).prctl(4,0,0,0,0)==0\nprint('ready',flush=True)\nassert sys.stdin.buffer.read(1)==b'r'\nassert f.read()==data\nprint('bytes preserved',flush=True)",
        )
        .unwrap();
        let mut reader = OpaqueReader(
            Command::new("python3")
                .arg(program)
                .arg(&old)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut output = std::io::BufReader::new(reader.0.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        assert_eq!(
            fs::read_dir(format!("/proc/{}/fd", reader.0.id()))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );

        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(&[], || {
            rotate_storage_backups(tmp.path(), &primary, 1).unwrap()
        });
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(!report.admission_refused);
        assert_eq!(report.deleted, 1);
        assert_eq!(report.bytes_deleted, u64::try_from(original.len()).unwrap());
        assert_eq!(report.bytes_reclaimed, 0);
        assert_eq!(report.unlinks_with_unobserved_readers, 1);
        assert_eq!(
            report.bytes_unlinked_with_unobserved_readers,
            u64::try_from(original.len()).unwrap()
        );
        assert_eq!(
            report.per_kind[BackupKind::ManualBackup.label()].unlinks_with_unobserved_readers,
            1
        );
        assert_eq!(
            report.per_kind[BackupKind::ManualBackup.label()]
                .bytes_unlinked_with_unobserved_readers,
            u64::try_from(original.len()).unwrap()
        );
        assert!(!old.exists());
        reader.0.stdin.take().unwrap().write_all(b"r").unwrap();
        line.clear();
        output.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "bytes preserved");
        assert!(reader.0.wait().unwrap().success());
        assert_eq!(fs::read(primary).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn periodic_retention_ranks_resident_and_native_history_together() {
        let tmp = TempDir::new().unwrap();
        let (primary, images) = mailbox_with_mixed_periodic_history(tmp.path());
        let generation_bytes = fs::metadata(&primary).unwrap().len();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(&[], || {
            let report = rotate_storage_backups(tmp.path(), &primary, 5).unwrap();
            assert!(report.failures.is_empty(), "{:?}", report.failures);
            assert_eq!(report.deleted, 8);
            assert_eq!(report.kept, 5);
            assert_eq!(report.bytes_deleted, 8 * generation_bytes);
            assert_eq!(report.bytes_retained(), 5 * generation_bytes);
            assert_eq!(report.window_images_deleted, 0);
            for (day, path) in &images {
                assert_eq!(path.exists(), *day >= 9, "{}", path.display());
            }
            assert_eq!(
                periodic_backup_footprint(tmp.path(), &primary, 5)
                    .unwrap()
                    .images,
                5
            );
            let unchanged = rotate_storage_backups(tmp.path(), &primary, 5).unwrap();
            assert!(unchanged.failures.is_empty(), "{:?}", unchanged.failures);
            assert_eq!(unchanged.deleted, 0);
            assert_eq!(unchanged.kept, 5);

            // An explicitly smaller window still reclaims the now-superseded
            // parked generations through the same verified deletion boundary.
            let reduced = rotate_storage_backups(tmp.path(), &primary, 1).unwrap();
            assert!(reduced.failures.is_empty(), "{:?}", reduced.failures);
            assert_eq!(reduced.deleted, 4);
            assert_eq!(reduced.kept, 1);
            assert!(images.iter().all(|(_, path)| !path.exists()));
            assert_eq!(
                periodic_backup_footprint(tmp.path(), &primary, 1)
                    .unwrap()
                    .images,
                1
            );
        });
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn periodic_retention_history_order_uses_generation_and_collision() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let history = tmp
            .path()
            .join("doctor/reclaimable/rotation-19990101T000000Z");
        create_fixture_directory(&history);
        let older = tmp.path().join("storage.sqlite3.bak.20000101_000000");
        let first = tmp.path().join("storage.sqlite3.bak.20000102_000000-01");
        let newest = history.join("storage.sqlite3.bak.20000102_000000-02");
        for (path, seconds) in [(&older, 3), (&first, 2), (&newest, 1)] {
            fs::copy(&primary, path).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
                )
                .unwrap();
        }
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(&[], || {
            rotate_storage_backups(tmp.path(), &primary, 2).unwrap()
        });
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.deleted, 2);
        assert_eq!(report.kept, 2);
        assert_eq!(report.window_images_deleted, 0);
        assert!(!older.exists());
        assert!(!first.exists());
        assert_eq!(fs::read(newest).unwrap(), fs::read(&primary).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn periodic_retention_shortens_the_window_by_numeric_generation_order() {
        // Crossing the two-digit suffix boundary defeats lexical filename
        // order. A parked newer image also defeats full-path ordering even
        // for equally padded suffixes. Neither is authority to discard it first.
        for (older_suffix, newer_suffix, parked_newer) in [
            ("99", "100", false),
            ("99", "100", true),
            ("01", "02", true),
        ] {
            let tmp = TempDir::new().unwrap();
            let primary = verified_mailbox(tmp.path());
            let live = fs::read(&primary).unwrap();
            let metadata_path = mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary);
            let metadata = fs::read(&metadata_path).unwrap();
            let generation_bytes = fs::metadata(&primary).unwrap().len();
            let newer_parent = if parked_newer {
                let history = tmp
                    .path()
                    .join("doctor/reclaimable/rotation-19990101T000000Z");
                fs::create_dir_all(&history).unwrap();
                history
            } else {
                tmp.path().to_path_buf()
            };
            let older = tmp.path().join(format!(
                "storage.sqlite3.bak.20000102_000000-{older_suffix}"
            ));
            let newer = newer_parent.join(format!(
                "storage.sqlite3.bak.20000102_000000-{newer_suffix}"
            ));
            for (path, seconds) in [(&older, 2_100_000_000), (&newer, 1)] {
                fs::copy(&primary, path).unwrap();
                fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_times(
                        fs::FileTimes::new()
                            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
                    )
                    .unwrap();
            }
            let refused = (1..=3)
                .map(|day| {
                    let path = tmp
                        .path()
                        .join(format!("storage.sqlite3.bak.1999120{day}_000000"));
                    fs::write(&path, b"incomplete export evidence").unwrap();
                    path
                })
                .collect::<Vec<_>>();

            // The exact slot plus five dated generations exhaust keep+3.
            // Three invalid older images must survive, so one window image
            // must go to permit publication, and the newer one must remain.
            let before = periodic_backup_footprint(tmp.path(), &primary, 3).unwrap();
            assert_eq!(before.images, 6);
            assert!(before.publication_refused());
            let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("AM_BACKUP_ROTATION_DELETE", "true")],
                || rotate_storage_backups(tmp.path(), &primary, 3).unwrap(),
            );
            assert_eq!(report.deleted, 1);
            assert_eq!(report.window_images_deleted, 1);
            assert!(!older.exists(), "the older collision must go first");
            assert_eq!(fs::read(newer).unwrap(), live);
            assert!(!report.inventory_incomplete);
            assert!(!report.admission_refused);
            assert_eq!(report.kept, 5);
            assert_eq!(report.failures.len(), 3);
            assert!(
                report
                    .failures
                    .iter()
                    .all(|failure| refused.contains(&failure.source))
            );
            assert_eq!(report.bytes_deleted, generation_bytes);
            assert_eq!(
                report.bytes_deleted + report.bytes_retained(),
                before.retained_bytes
            );
            for path in refused {
                assert_eq!(fs::read(path).unwrap(), b"incomplete export evidence");
            }
            assert_eq!(fs::read(&primary).unwrap(), live);
            assert_eq!(fs::read(metadata_path).unwrap(), metadata);
            admit_periodic_publication(tmp.path(), &primary, 3).unwrap();
            assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
        }
    }

    #[cfg(unix)]
    #[test]
    fn periodic_retention_reenabled_after_staging_honors_the_current_keep_count() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let live = fs::read(&primary).unwrap();
        let metadata_path = mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary);
        let metadata = fs::read(&metadata_path).unwrap();
        for day in 1..=4 {
            fs::copy(
                &primary,
                tmp.path()
                    .join(format!("storage.sqlite3.bak.200001{day:02}_000000")),
            )
            .unwrap();
        }

        // Exercise the real move-only producer of native history. Its old
        // keep decision must not become permanent deletion authority when
        // the operator later raises the window and re-enables reclamation.
        let staged = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("AM_BACKUP_ROTATION_DELETE", "false"),
                ("AM_BACKUP_KEEP_COUNT", "2"),
            ],
            || rotate_storage_backups(tmp.path(), &primary, resolved_keep_per_kind()).unwrap(),
        );
        assert!(staged.failures.is_empty(), "{:?}", staged.failures);
        assert!(!staged.admission_refused);
        assert_eq!((staged.staged, staged.deleted, staged.kept), (3, 0, 2));
        let history = inspect_historical_backups(tmp.path(), &primary, MAX_INVENTORY_ENTRIES);
        assert!(!history.incomplete);
        assert_eq!(history.eligible.len(), 3);
        assert!(admit_periodic_publication(tmp.path(), &primary, 2).is_err());

        let retained = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("AM_BACKUP_ROTATION_DELETE", "true"),
                ("AM_BACKUP_KEEP_COUNT", "5"),
            ],
            || rotate_storage_backups(tmp.path(), &primary, resolved_keep_per_kind()).unwrap(),
        );
        assert!(retained.failures.is_empty(), "{:?}", retained.failures);
        assert!(!retained.admission_refused);
        assert_eq!(
            (retained.staged, retained.deleted, retained.kept),
            (0, 0, 5)
        );
        assert_eq!(retained.bytes_retained(), staged.bytes_retained());
        assert_eq!(retained.window_images_deleted, 0);
        admit_periodic_publication(tmp.path(), &primary, 5).unwrap();
        for (path, _) in &history.eligible {
            assert_eq!(fs::read(path).unwrap(), live);
        }

        // Reducing the current window makes exactly those older generations
        // eligible again, without disturbing the slot or verified authority.
        let reclaimed = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("AM_BACKUP_ROTATION_DELETE", "true"),
                ("AM_BACKUP_KEEP_COUNT", "2"),
            ],
            || rotate_storage_backups(tmp.path(), &primary, resolved_keep_per_kind()).unwrap(),
        );
        assert!(reclaimed.failures.is_empty(), "{:?}", reclaimed.failures);
        assert!(!reclaimed.admission_refused);
        assert_eq!(
            (reclaimed.staged, reclaimed.deleted, reclaimed.kept),
            (0, 3, 2)
        );
        assert_eq!(reclaimed.window_images_deleted, 0);
        assert_eq!(
            reclaimed.bytes_deleted + reclaimed.bytes_retained(),
            staged.bytes_retained()
        );
        assert!(history.eligible.iter().all(|(path, _)| !path.exists()));
        assert_eq!(
            fs::read(tmp.path().join("storage.sqlite3.bak.20000104_000000")).unwrap(),
            live
        );
        assert_eq!(fs::read(&primary).unwrap(), live);
        assert_eq!(fs::read(metadata_path).unwrap(), metadata);
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn periodic_retention_interrupted_history_does_not_displace_the_keep_window() {
        let tmp = TempDir::new().unwrap();
        let (primary, images) = mailbox_with_mixed_periodic_history(tmp.path());
        let live = fs::read(&primary).unwrap();
        let generation_bytes = fs::metadata(&primary).unwrap().len();
        let marker = tmp
            .path()
            .join("doctor/reclaimable/rotation-19991231T235959Z/manifest.json");
        let unfinished = b"interrupted recovery; preserve every transaction payload";
        fs::write(&marker, unfinished).unwrap();

        // The newest dated images happen to be in the interrupted directory.
        // They consume publication capacity but cannot displace independently
        // retained resident generations, or be deleted to satisfy the quota.
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            || rotate_storage_backups(tmp.path(), &primary, 3).unwrap(),
        );
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(!report.admission_refused);
        assert!(!report.inventory_incomplete);
        assert_eq!((report.staged, report.deleted, report.kept), (0, 2, 12));
        assert_eq!(report.per_kind["protected_quarantine"].kept, 9);
        assert_eq!(report.per_kind[BackupKind::ManualBackup.label()].kept, 3);
        assert_eq!(report.window_images_deleted, 0);
        assert_eq!(report.bytes_deleted, 2 * generation_bytes);
        assert_eq!(
            report.bytes_retained(),
            11 * generation_bytes + u64::try_from(unfinished.len()).unwrap()
        );
        for (day, path) in &images {
            if path.parent() == Some(tmp.path()) && *day < 6 {
                assert!(!path.exists(), "{}", path.display());
            } else {
                assert_eq!(fs::read(path).unwrap(), live, "{}", path.display());
            }
        }
        assert_eq!(fs::read(marker).unwrap(), unfinished);
        let footprint = periodic_backup_footprint(tmp.path(), &primary, 3).unwrap();
        assert_eq!(footprint.images, 11);
        assert_eq!(footprint.retained_bytes, report.bytes_retained());
        assert!(footprint.publication_refused());
        assert_eq!(fs::read(&primary).unwrap(), live);
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn slow_inventory_background_turns_reclaim_with_the_original_budget() {
        let tmp = TempDir::new().unwrap();
        let primary = mailbox_with_backlog(tmp.path());
        let live = fs::read(&primary).unwrap();
        let before = names_on_disk(tmp.path());
        let work_time = Duration::from_millis(50);
        let rotate = |background| {
            let budget = if background {
                RotationWorkBudget::background(work_time)
            } else {
                RotationWorkBudget::strict(Instant::now().checked_add(work_time))
            };
            let deadline = budget.deadline.unwrap();
            let mut delayed = false;
            let report = rotate_storage_backups_impl(
                tmp.path(),
                &primary,
                3,
                stage_backup_noreplace,
                None,
                budget,
                |_| {
                    if !delayed {
                        // Model a slow read_dir/metadata operation in the real
                        // inventory, without changing the original deadline.
                        std::thread::sleep(
                            deadline.saturating_duration_since(Instant::now())
                                + Duration::from_millis(1),
                        );
                        delayed = true;
                    }
                },
            )
            .unwrap();
            assert!(delayed);
            assert!(report.deadline_reached(), "{report:?}");
            assert!(!report.inventory_incomplete, "{report:?}");
            assert!(!report.admission_refused, "{report:?}");
            assert!(report.failures.is_empty(), "{report:?}");
            report
        };

        // This was the production background path: every bounded retry paid
        // for a complete inventory but reached no pin or eviction whatsoever.
        for _ in 0..2 {
            let strict = rotate(false);
            assert!(strict.work_deferred());
            assert_eq!((strict.deleted, strict.kept), (0, 10));
            assert_eq!(names_on_disk(tmp.path()), before);
        }
        for pass in 0..7 {
            let report = rotate(true);
            assert_eq!(report.deleted, 1, "pass {pass}: {report:?}");
            assert_eq!(report.kept, 9 - pass);
            assert_eq!(report.work_deferred(), pass < 6, "{report:?}");
            assert_eq!(fs::read(&primary).unwrap(), live);
            assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
        }
        let footprint = periodic_backup_footprint(tmp.path(), &primary, 3).unwrap();
        assert_eq!(footprint.images, 3);
        assert!(!footprint.publication_refused());
    }

    #[cfg(unix)]
    #[test]
    fn empty_directory_cleanup_consumes_the_background_first_unit() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        for day in [1, 2] {
            create_fixture_directory(
                tmp.path()
                    .join(format!("doctor/reclaimable/rotation-2000010{day}T000000Z")),
            );
        }
        let guard = mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
        let deadline = Instant::now();
        let admitted_at = deadline
            .checked_sub(Duration::from_millis(1))
            .expect("fixture clock must have one millisecond of history");
        let mut first_unit = Some(admitted_at);
        let mut remaining = MAX_RECLAIM_DIRECTORIES_PER_PASS;
        let mut report = RotateReport::default();
        let mut admissions = 0;
        reclaim_empty_rotation_directories(
            tmp.path(),
            MAX_INVENTORY_ENTRIES,
            &mut remaining,
            Some(deadline),
            &mut first_unit,
            &mut report,
            |admitted| {
                admissions += 1;
                assert_eq!(admitted, Some(admitted_at));
                guard.revalidate()
            },
        )
        .unwrap();
        assert_eq!(admissions, 1);
        assert!(first_unit.is_none());
        assert_eq!(report.empty_directories_deleted, 1);
        assert!(report.deadline_reached() && report.work_deferred());
        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(remaining, MAX_RECLAIM_DIRECTORIES_PER_PASS - 1);
        assert_eq!(
            fs::read_dir(tmp.path().join("doctor/reclaimable"))
                .unwrap()
                .count(),
            1
        );
        guard.revalidate().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn empty_directory_cleanup_preserves_a_busy_pin_and_verifies_before_payload_eviction() {
        use std::os::fd::AsRawFd as _;

        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
        let original = fs::read(&backup).unwrap();
        let empty = tmp
            .path()
            .join("doctor/reclaimable/rotation-20000101T000000Z");
        create_fixture_directory(&empty);
        let reader = fs::File::open(&backup).unwrap();
        let lock = nix::libc::flock {
            l_type: i16::try_from(nix::libc::F_RDLCK).unwrap(),
            l_whence: i16::try_from(nix::libc::SEEK_SET).unwrap(),
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        nix::fcntl::fcntl(&reader, nix::fcntl::FcntlArg::F_SETLK(&lock)).unwrap();
        let fdinfo = format!("/proc/thread-self/fdinfo/{}", reader.as_raw_fd());
        assert!(fs::read_to_string(&fdinfo).unwrap().contains("POSIX"));

        let report = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(!report.admission_refused);
        assert_eq!(report.empty_directories_deleted, 1);
        assert_eq!(report.deleted, 0);
        assert!(!empty.exists());
        // No new open/close of the pinned inode may release this reader's lock.
        assert!(fs::read_to_string(&fdinfo).unwrap().contains("POSIX"));
        drop(reader);

        create_fixture_directory(&empty);
        for day in 1..=4 {
            fs::copy(
                &primary,
                tmp.path()
                    .join(format!("storage.sqlite3.bak.2000010{day}_000000")),
            )
            .unwrap();
        }
        let report = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(!report.admission_refused);
        assert_eq!(report.empty_directories_deleted, 1);
        assert_eq!(report.deleted, 2);
        assert_eq!(fs::read(&backup).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn zero_or_expired_background_budget_does_not_admit_a_first_unit() {
        let tmp = TempDir::new().unwrap();
        let primary = mailbox_with_backlog(tmp.path());
        let before = names_on_disk(tmp.path());
        let zero =
            rotate_storage_backups_in_background(tmp.path(), &primary, 3, Duration::ZERO).unwrap();
        assert!(zero.deadline_reached() && zero.work_deferred());
        assert_eq!((zero.deleted, zero.kept), (0, 10));
        assert!(zero.failures.is_empty(), "{zero:?}");
        assert!(!zero.admission_refused);

        let budget = RotationWorkBudget::background(Duration::from_millis(1));
        std::thread::sleep(
            budget
                .deadline
                .unwrap()
                .saturating_duration_since(Instant::now())
                + Duration::from_millis(1),
        );
        let expired = rotate_storage_backups_impl(
            tmp.path(),
            &primary,
            3,
            stage_backup_noreplace,
            None,
            budget,
            |_| {},
        )
        .unwrap();
        assert!(expired.deadline_reached() && expired.work_deferred());
        assert_eq!((expired.deleted, expired.kept), (0, 10));
        assert!(expired.failures.is_empty(), "{expired:?}");
        assert!(!expired.admission_refused);
        assert_eq!(names_on_disk(tmp.path()), before);
    }

    #[cfg(unix)]
    #[test]
    fn spent_budget_leaves_the_backlog_for_the_next_pass() {
        let control = TempDir::new().unwrap();
        let control_primary = mailbox_with_backlog(control.path());
        let unbudgeted = rotate_storage_backups(control.path(), &control_primary, 3).unwrap();
        assert!(unbudgeted.deleted > 0);

        let tmp = TempDir::new().unwrap();
        let primary = mailbox_with_backlog(tmp.path());
        let before = names_on_disk(tmp.path());
        let spent = rotate_storage_backups_within(tmp.path(), &primary, 3, Duration::ZERO).unwrap();
        assert!(spent.deadline_reached());
        assert!(spent.work_deferred());
        assert_eq!(spent.deleted, 0);
        assert!(spent.failures.is_empty(), "{:?}", spent.failures);
        assert!(!spent.admission_refused);
        assert_eq!(
            spent.kept,
            unbudgeted.kept + unbudgeted.deleted,
            "a spent budget counts what it left as kept"
        );
        assert_eq!(names_on_disk(tmp.path()), before);

        // The background pass has no budget: same evictions, same kept set.
        let next = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
        assert!(!next.deadline_reached());
        assert_eq!(next.deleted, unbudgeted.deleted);
        assert_eq!(next.kept, unbudgeted.kept);
        assert_eq!(
            names_on_disk(tmp.path()),
            names_on_disk(control.path()),
            "the kept set must not depend on which pass reclaimed the backlog"
        );
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn slow_pin_admission_allows_one_complete_reclaim_unit_per_slice() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let paths: Vec<_> = (1..=3)
            .map(|day| {
                let path = tmp
                    .path()
                    .join(format!("storage.sqlite3.bak.2000010{day}_000000"));
                fs::copy(&primary, &path).unwrap();
                path
            })
            .collect();
        for remaining in (1..=3).rev() {
            let guard =
                mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
            let pending = paths
                .iter()
                .filter(|path| path.exists())
                .map(|path| PendingReclaim {
                    path: path.clone(),
                    metadata: fs::metadata(path).unwrap(),
                    historical: false,
                    within_window: false,
                })
                .collect();
            // Model the deadline having elapsed in the required pin check.
            // The actual candidate verification and unlink remain real.
            let mut budget = ReclaimBudget {
                attempted: 0,
                bytes: 0,
                byte_limit: u64::MAX,
                publication: None,
                deadline: Some(Instant::now()),
                deadline_reached: false,
            };
            let mut report = RotateReport::default();
            reclaim_pending(&primary, pending, &guard, &mut budget, &mut report);
            assert_eq!(report.deleted, 1, "{report:?}");
            assert_eq!(report.kept, remaining - 1);
            assert_eq!(budget.attempted, 1);
            assert!(budget.deadline_reached);
            assert_eq!(report.work_deferred(), remaining > 1);
            assert_eq!(report.failures, Vec::<RotationFailure>::new());
            guard.revalidate().unwrap();
        }
        assert!(paths.iter().all(|path| !path.exists()));
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn absent_snapshot_metadata_does_not_repeat_impossible_deletes_in_bounded_slices() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        fs::rename(
            mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary),
            tmp.path().join("preserved-metadata"),
        )
        .unwrap();
        for number in 0..130 {
            fs::copy(
                &primary,
                tmp.path().join(format!(
                    "storage.sqlite3.bak.20000101_00{:02}{:02}",
                    number / 60,
                    number % 60,
                )),
            )
            .unwrap();
        }
        let before = names_on_disk(tmp.path());
        let report =
            rotate_storage_backups_within(tmp.path(), &primary, 3, Duration::from_secs(3600))
                .unwrap();
        assert_eq!(report.kept, 131, "{report:?}");
        assert_eq!(report.evicted(), 0, "{report:?}");
        assert!(
            !report.work_deferred(),
            "no possible delete remains unfinished"
        );
        assert!(!report.admission_refused, "{report:?}");
        assert!(!report.completed_pin_search_without_match);
        let error = admit_periodic_publication(tmp.path(), &primary, 3).unwrap_err();
        assert!(periodic_publication_budget_exhausted(&error));
        assert_eq!(names_on_disk(tmp.path()), before);
    }

    #[cfg(unix)]
    #[test]
    fn incident_deletion_without_a_pin_cannot_hide_the_periodic_repair_allowance() {
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "1")],
            || {
                let tmp = TempDir::new().unwrap();
                let primary = mailbox_with_backlog(tmp.path());
                fs::rename(
                    mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary),
                    tmp.path().join("preserved-metadata"),
                )
                .unwrap();
                for number in 0..130 {
                    fs::copy(
                        &primary,
                        tmp.path().join(format!("storage.sqlite3.corrupt-{number}")),
                    )
                    .unwrap();
                }
                let before = names_on_disk(tmp.path());
                let report = rotate_storage_backups_within(
                    tmp.path(),
                    &primary,
                    3,
                    Duration::from_secs(3600),
                )
                .unwrap();
                assert_eq!(report.kept, 140, "{report:?}");
                assert_eq!(report.evicted(), 0, "{report:?}");
                assert!(!report.work_deferred(), "{report:?}");
                assert!(!report.admission_refused, "{report:?}");
                let error = admit_periodic_publication(tmp.path(), &primary, 3).unwrap_err();
                assert!(periodic_publication_budget_exhausted(&error));
                assert_eq!(names_on_disk(tmp.path()), before);
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn spent_budget_does_not_acquire_snapshot_authority() {
        use fs2::FileExt as _;

        let tmp = TempDir::new().unwrap();
        let (primary, _) = mailbox_with_mixed_periodic_history(tmp.path());
        let generation_bytes = fs::metadata(&primary).unwrap().len();
        let protected = tmp
            .path()
            .join("doctor/reclaimable/rotation-19991230T235959Z");
        fs::create_dir_all(&protected).unwrap();
        fs::copy(
            &primary,
            protected.join("storage.sqlite3.bak.19991230_000000"),
        )
        .unwrap();
        let manifest = b"interrupted recovery must retain its complete transaction";
        fs::write(protected.join("manifest.json"), manifest).unwrap();
        let incident = b"independent incident evidence";
        fs::write(
            tmp.path().join("storage.sqlite3.corrupt-evidence"),
            incident,
        )
        .unwrap();

        // Hold the real authority directly, without first acquiring retention's
        // recovery election or selecting a pin. Trying admission would refuse
        // and could create control files before reaching the per-file budget.
        let owner = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(tmp.path().join("storage.sqlite3.bak.authority.lock"))
            .unwrap();
        owner.try_lock_exclusive().unwrap();
        let paths = || {
            walkdir::WalkDir::new(tmp.path())
                .min_depth(1)
                .into_iter()
                .map(|entry| entry.unwrap().into_path())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = paths();
        let contents = before
            .iter()
            .filter(|path| path.is_file())
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect::<Vec<_>>();
        let rotate = |budget| {
            mcp_agent_mail_core::config::with_process_env_overrides_for_test(&[], || {
                rotate_storage_backups_within(tmp.path(), &primary, 3, budget).unwrap()
            })
        };

        let spent = rotate(Duration::ZERO);
        assert!(spent.deadline_reached());
        assert!(!spent.admission_refused, "{:?}", spent.failures);
        assert!(!spent.inventory_incomplete);
        assert!(spent.failures.is_empty(), "{:?}", spent.failures);
        assert_eq!(spent.evicted(), 0);
        assert_eq!(spent.empty_directories_deleted, 0);
        assert_eq!(spent.kept, 16);
        assert_eq!(spent.per_kind[BackupKind::ManualBackup.label()].kept, 13);
        assert_eq!(spent.per_kind["protected_quarantine"].kept, 2);
        assert_eq!(spent.per_kind[BackupKind::Corrupt.label()].kept, 1);
        assert_eq!(
            spent.bytes_retained(),
            14 * generation_bytes
                + u64::try_from(manifest.len()).unwrap()
                + u64::try_from(incident.len()).unwrap()
        );
        assert_eq!(
            paths(),
            before,
            "a deferred pass must not create control state"
        );
        for (path, bytes) in contents {
            assert_eq!(fs::read(&path).unwrap(), bytes, "{}", path.display());
        }

        // This is real contention, not an inventory that happens to fit the
        // window: with time remaining the same pass must still try admission.
        let contended = rotate(Duration::from_secs(3600));
        assert!(!contended.deadline_reached());
        assert!(contended.admission_refused);
        assert!(!contended.inventory_incomplete);
        assert_eq!(contended.failures.len(), 1);
        assert_eq!(contended.failures[0].source, primary);
        assert_eq!(contended.evicted(), 0);
        assert_eq!(contended.kept, spent.kept);
        assert_eq!(contended.bytes_retained(), spent.bytes_retained());
    }

    #[cfg(unix)]
    #[test]
    fn budget_not_reached_changes_nothing() {
        let control = TempDir::new().unwrap();
        let control_primary = mailbox_with_backlog(control.path());
        let unbudgeted = rotate_storage_backups(control.path(), &control_primary, 3).unwrap();

        let tmp = TempDir::new().unwrap();
        let primary = mailbox_with_backlog(tmp.path());
        let ample = Duration::from_secs(3600);
        let report = rotate_storage_backups_within(tmp.path(), &primary, 3, ample).unwrap();
        assert!(!report.deadline_reached());
        assert_eq!(report.deleted, unbudgeted.deleted);
        assert_eq!(report.kept, unbudgeted.kept);
        assert_eq!(names_on_disk(tmp.path()), names_on_disk(control.path()));
    }

    #[cfg(unix)]
    #[test]
    fn spent_budget_leaves_empty_rotation_directories_for_the_next_pass() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let empties = [1, 2, 3].map(|n| {
            let directory = tmp
                .path()
                .join(format!("doctor/reclaimable/rotation-1999122{n}T235959Z"));
            create_fixture_directory(&directory);
            directory
        });

        let spent = rotate_storage_backups_within(tmp.path(), &primary, 3, Duration::ZERO).unwrap();
        assert!(spent.deadline_reached());
        assert_eq!(spent.empty_directories_deleted, 0);
        assert!(spent.failures.is_empty(), "{:?}", spent.failures);
        assert!(empties.iter().all(|directory| directory.is_dir()));

        let next = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
        assert!(!next.deadline_reached());
        assert_eq!(next.empty_directories_deleted, 3);
        assert!(empties.iter().all(|directory| !directory.exists()));
    }

    #[cfg(unix)]
    #[test]
    fn periodic_cycles_reclaim_disk_and_historical_staging() {
        use std::os::unix::fs::MetadataExt as _;
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let staged = tmp
            .path()
            .join("doctor/reclaimable/rotation-19991231T235959Z");
        create_fixture_directory(&staged);
        fs::copy(&primary, staged.join("storage.sqlite3.bak.20000101_000000")).unwrap();
        fs::write(
            staged.join("storage.sqlite3.corrupt-evidence"),
            b"incident evidence",
        )
        .unwrap();
        let live = fs::read(&primary).unwrap();
        let generation_blocks = fs::metadata(&primary).unwrap().blocks();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            || {
                // 30 days of hourly generations without sleeps or a mocked FS.
                for cycle in 0..720 {
                    admit_periodic_publication(tmp.path(), &primary, 3).unwrap();
                    let day = cycle / 24 + 1;
                    let hour = cycle % 24;
                    let generation = tmp
                        .path()
                        .join(format!("storage.sqlite3.bak.200001{day:02}_{hour:02}0000"));
                    fs::copy(&primary, &generation).unwrap();
                    let report = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
                    assert!(report.failures.is_empty(), "{:?}", report.failures);
                    let inventory = inspect_storage_backups(&primary).unwrap();
                    let history =
                        inspect_historical_backups(tmp.path(), &primary, MAX_INVENTORY_ENTRIES);
                    assert!(!history.incomplete);
                    // The window spans both locations, including initial
                    // cycles before the parked generation is superseded.
                    assert!(inventory.artifact_count + history.periodic.len() <= 4);
                    let blocks: u64 = inventory
                        .artifacts
                        .iter()
                        .map(|artifact| fs::metadata(&artifact.path).unwrap().blocks())
                        .chain(
                            history
                                .eligible
                                .iter()
                                .map(|(_, metadata)| metadata.blocks()),
                        )
                        .sum();
                    assert!(
                        blocks
                            <= fs::metadata(mcp_agent_mail_db::snapshot::snapshot_bak_path(
                                &primary
                            ))
                            .unwrap()
                            .blocks()
                                + 3 * generation_blocks
                    );
                    assert_eq!(report.bytes_unconfirmed_deletions, 0);
                    assert_eq!(
                        report.bytes_retained(),
                        inventory
                            .artifacts
                            .iter()
                            .map(|artifact| artifact.bytes)
                            .sum::<u64>()
                            + history.bytes
                    );
                }
            },
        );
        assert!(!staged.join("storage.sqlite3.bak.20000101_000000").exists());
        assert_eq!(
            fs::read(staged.join("storage.sqlite3.corrupt-evidence")).unwrap(),
            b"incident evidence"
        );
        assert_eq!(fs::read(primary).unwrap(), live);
    }

    #[test]
    fn publication_budget_counts_previously_staged_material() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        let staged = tmp.path().join("doctor/reclaimable/rotation-old");
        create_fixture_directory(&staged);
        for index in 0..6 {
            fs::write(
                staged.join(format!("storage.sqlite3.bak.20000101_00000{index}")),
                b"retained",
            )
            .unwrap();
        }
        assert!(admit_periodic_publication(tmp.path(), &primary, 3).is_err());
        assert_eq!(fs::read_dir(staged).unwrap().count(), 6);
    }

    #[test]
    fn byte_budget_refuses_large_history_below_the_count_limit() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        fs::write(&primary, b"live size estimate").unwrap();
        let history = tmp
            .path()
            .join("doctor/reclaimable/rotated-backups-recorded");
        create_fixture_directory(&history);
        fs::write(history.join("manifest.json"), b"operator restore authority").unwrap();
        let backup = history.join("storage.sqlite3.bak.20000101_000000");
        let file = fs::File::create(&backup).unwrap();
        // A sparse fixture exercises logical-byte admission without consuming
        // half a GiB in the test filesystem.
        file.set_len(PERIODIC_BYTES_FLOOR + 1).unwrap();
        drop(file);
        let error = admit_periodic_publication(tmp.path(), &primary, 3).unwrap_err();
        assert!(periodic_publication_budget_exhausted(&error));
        assert!(error.to_string().contains("1 images"));
        assert!(error.to_string().contains("retained bytes"));
        assert_eq!(
            fs::metadata(backup).unwrap().len(),
            PERIODIC_BYTES_FLOOR + 1
        );
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn reclamation_shortens_the_window_using_confirmed_aggregate_capacity() {
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt as _;

        for failed_oldest in [false, true] {
            let tmp = TempDir::new().unwrap();
            let primary = verified_mailbox(tmp.path());
            let live = fs::read(&primary).unwrap();
            let generation_bytes = u64::try_from(live.len()).unwrap();
            let oldest = tmp.path().join("storage.sqlite3.bak.20000101_000000");
            let newer = tmp.path().join("storage.sqlite3.bak.20000102_000000");
            fs::copy(&primary, &oldest).unwrap();
            fs::copy(&primary, &newer).unwrap();
            if failed_oldest {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&oldest)
                    .unwrap()
                    .write_all(b"interrupted export")
                    .unwrap();
            }
            let oldest_bytes = fs::read(&oldest).unwrap();
            let valid_blocks = fs::metadata(if failed_oldest { &newer } else { &oldest })
                .unwrap()
                .blocks();

            let history = tmp
                .path()
                .join("doctor/reclaimable/rotated-backups-recorded");
            create_fixture_directory(&history);
            let manifest = history.join("manifest.json");
            let manifest_bytes = b"operator restore authority";
            fs::write(&manifest, manifest_bytes).unwrap();
            let evidence = history.join("recovery-evidence.bin");
            let evidence_bytes = PERIODIC_BYTES_FLOOR
                - 3 * generation_bytes
                - u64::try_from(manifest_bytes.len()).unwrap();
            fs::File::create(&evidence)
                .unwrap()
                .set_len(evidence_bytes)
                .unwrap();
            let evidence_inode = fs::metadata(&evidence).unwrap().ino();

            // Resident bytes alone are small. The complete retained footprint
            // exactly fills the byte ceiling, leaving no room for the next
            // publication; count-based rotation would select no candidates.
            let error = admit_periodic_publication(tmp.path(), &primary, 3).unwrap_err();
            assert!(periodic_publication_budget_exhausted(&error));
            assert!(error.to_string().contains("3 images"));
            let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("AM_BACKUP_ROTATION_DELETE", "true")],
                || rotate_storage_backups(tmp.path(), &primary, 3).unwrap(),
            );
            assert_eq!(report.deleted, 1);
            assert_eq!(report.bytes_deleted, generation_bytes);
            assert_eq!(report.bytes_reclaimed, valid_blocks * 512);
            assert_eq!(
                report.bytes_retained(),
                PERIODIC_BYTES_FLOOR - generation_bytes
            );
            assert_eq!(report.unconfirmed_deletions, 0);
            assert!(!report.admission_refused);
            if failed_oldest {
                // A failed candidate cannot be subtracted from the quota or
                // indefinitely starve a later valid generation in the window.
                assert_eq!(fs::read(&oldest).unwrap(), oldest_bytes);
                assert!(!newer.exists());
                assert_eq!(report.failures.len(), 1);
                assert_eq!(report.failures[0].source, oldest);
            } else {
                assert!(!oldest.exists());
                assert_eq!(fs::read(&newer).unwrap(), live);
                assert_eq!(report.failures.len(), 0);
            }
            admit_periodic_publication(tmp.path(), &primary, 3).unwrap();
            let next = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("AM_BACKUP_ROTATION_DELETE", "true")],
                || rotate_storage_backups(tmp.path(), &primary, 3).unwrap(),
            );
            assert_eq!(
                next.deleted, 0,
                "restored capacity keeps the remaining window"
            );
            assert!(next.failures.is_empty(), "{:?}", next.failures);
            assert_eq!(next.bytes_retained(), report.bytes_retained());
            assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
            let retained_evidence = fs::metadata(&evidence).unwrap();
            assert_eq!(retained_evidence.len(), evidence_bytes);
            assert_eq!(retained_evidence.ino(), evidence_inode);
            assert_eq!(fs::read(&primary).unwrap(), live);
            assert_eq!(
                fs::read(mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary)).unwrap(),
                live
            );
            assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
        }
    }

    #[cfg(unix)]
    #[test]
    fn protected_history_count_can_shorten_the_resident_window() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let generation_bytes = fs::metadata(&primary).unwrap().len();
        let oldest = tmp.path().join("storage.sqlite3.bak.20000101_000000");
        let newer = tmp.path().join("storage.sqlite3.bak.20000102_000000");
        fs::copy(&primary, &oldest).unwrap();
        fs::copy(&primary, &newer).unwrap();
        let history = tmp
            .path()
            .join("doctor/reclaimable/rotated-backups-recorded");
        create_fixture_directory(&history);
        fs::write(history.join("manifest.json"), b"restore authority").unwrap();
        for day in 1..=3 {
            fs::copy(
                &primary,
                history.join(format!("storage.sqlite3.bak.1999120{day}_000000")),
            )
            .unwrap();
        }
        let error = admit_periodic_publication(tmp.path(), &primary, 3).unwrap_err();
        assert!(periodic_publication_budget_exhausted(&error));
        assert!(error.to_string().contains("6 images"));
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            || rotate_storage_backups(tmp.path(), &primary, 3).unwrap(),
        );
        assert_eq!(report.deleted, 1);
        assert_eq!(report.bytes_deleted, generation_bytes);
        assert_eq!(report.bytes_retained(), 5 * generation_bytes + 17);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(!oldest.exists());
        assert!(newer.exists());
        assert_eq!(fs::read_dir(&history).unwrap().count(), 4);
        admit_periodic_publication(tmp.path(), &primary, 3).unwrap();
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    #[test]
    fn manual_and_sidecar_backups_do_not_consume_periodic_count_slots() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        for index in 0..12 {
            fs::write(
                tmp.path()
                    .join(format!("storage.sqlite3.manual-backup-{index}")),
                b"manual",
            )
            .unwrap();
            fs::write(
                tmp.path()
                    .join(format!("storage.sqlite3-wal.bak.20000101_0000{index:02}")),
                b"wal",
            )
            .unwrap();
        }
        admit_periodic_publication(tmp.path(), &primary, 3).unwrap();
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 24);
    }

    #[cfg(unix)]
    #[test]
    fn recorded_and_interrupted_quarantines_remain_recoverable_and_accounted() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let generation_bytes = fs::metadata(&primary).unwrap().len();
        let mut expected_retained = generation_bytes;
        for (name, marker) in [
            ("rotation-20000101T000000Z", "actions.jsonl"),
            ("rotated-backups-script", "manifest.json"),
            ("proactive-staging-script", "manifest.json"),
        ] {
            let directory = tmp.path().join("doctor/reclaimable").join(name);
            create_fixture_directory(&directory);
            fs::copy(
                &primary,
                directory.join("storage.sqlite3.bak.20000101_000000"),
            )
            .unwrap();
            fs::write(directory.join(marker), b"restore/resume authority").unwrap();
            expected_retained += generation_bytes + 24;
        }
        let completed = tmp
            .path()
            .join("doctor/reclaimable/rotation-19991231T235959Z");
        create_fixture_directory(&completed);
        let retired = completed.join("storage.sqlite3.bak.20000101_000000");
        fs::copy(&primary, &retired).unwrap();
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            // Only the publication slot is in-window. Recorded transaction
            // payloads remain protected even when their generations expire.
            || rotate_storage_backups(tmp.path(), &primary, 1).unwrap(),
        );
        assert_eq!(report.deleted, 1);
        assert_eq!(report.bytes_deleted, generation_bytes);
        assert_eq!(report.bytes_retained(), expected_retained);
        assert_eq!(report.per_kind["protected_quarantine"].kept, 6);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(!retired.exists());
        for name in [
            "rotation-20000101T000000Z",
            "rotated-backups-script",
            "proactive-staging-script",
        ] {
            assert_eq!(
                fs::read(
                    tmp.path()
                        .join("doctor/reclaimable")
                        .join(name)
                        .join("storage.sqlite3.bak.20000101_000000")
                )
                .unwrap(),
                fs::read(&primary).unwrap()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_historical_verification_preserves_evidence_and_completed_accounting() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let directory = tmp
            .path()
            .join("doctor/reclaimable/rotation-19991231T235959Z");
        create_fixture_directory(&directory);
        fs::copy(
            &primary,
            directory.join("storage.sqlite3.bak.20000101_000000"),
        )
        .unwrap();
        let invalid = directory.join("storage.sqlite3.bak.20000102_000000");
        fs::write(&invalid, b"failed backup verification").unwrap();
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            // Both historical candidates are beyond the shared keep window;
            // failed verification still preserves the incomplete payload.
            || rotate_storage_backups(tmp.path(), &primary, 1).unwrap(),
        );
        assert_eq!(report.deleted, 1);
        assert_eq!(report.bytes_deleted, fs::metadata(&primary).unwrap().len());
        assert_eq!(
            report.bytes_retained(),
            fs::metadata(&primary).unwrap().len() + 26
        );
        assert_eq!(report.failures.len(), 1);
        assert!(!report.failures[0].deletion_completed);
        assert_eq!(fs::read(invalid).unwrap(), b"failed backup verification");
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_quarantine_inventory_is_not_a_repairable_budget_refusal() {
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("doctor")).unwrap();
        let error = admit_periodic_publication(tmp.path(), &primary, 3).unwrap_err();
        assert!(!periodic_publication_budget_exhausted(&error));
        let report = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
        assert!(report.inventory_incomplete);
        assert!(report.admission_refused);
        assert_eq!(report.bytes_reclaimed, 0);
        assert_ne!(report.failures.len(), 0);
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn bounded_cleanup_advances_past_a_repeatedly_refused_generation() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let invalid = tmp.path().join("storage.sqlite3.bak.20000101_000000");
        let valid = tmp.path().join("storage.sqlite3.bak.20000102_000000");
        fs::write(&invalid, b"incomplete export evidence").unwrap();
        fs::copy(&primary, &valid).unwrap();
        let guard = mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
        for pass in 0..2 {
            let pending = [&invalid, &valid]
                .into_iter()
                .map(|path| PendingReclaim {
                    path: path.clone(),
                    metadata: fs::metadata(path).unwrap(),
                    historical: false,
                    within_window: false,
                })
                .collect();
            // A zero byte allowance still admits one oversized candidate.
            // Repeated refusal of that candidate must not starve the next one.
            let mut budget = ReclaimBudget {
                attempted: 0,
                bytes: 0,
                byte_limit: 0,
                publication: None,
                deadline: None,
                deadline_reached: false,
            };
            let mut report = RotateReport::default();
            reclaim_pending(&primary, pending, &guard, &mut budget, &mut report);
            assert_eq!(budget.attempted, 1);
            assert_eq!(report.deleted, pass);
            assert_eq!(fs::read(&invalid).unwrap(), b"incomplete export evidence");
            assert_eq!(
                report.bytes_retained(),
                fs::metadata(&invalid).unwrap().len()
                    + if pass == 0 {
                        fs::metadata(&valid).unwrap().len()
                    } else {
                        0
                    }
            );
        }
        assert!(!valid.exists());
        drop(guard);
        assert!(mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some());
    }

    /// An older file refused on an earlier pass sits behind the cursor, and it
    /// still goes before the window. The window then goes only if that ends
    /// the refusal: the limit here is 6, and two older images go first.
    #[cfg(unix)]
    #[test]
    fn window_images_go_last_and_only_to_reopen_publication() {
        for (count, window_deleted) in [(7, 0), (8, 1), (9, 0)] {
            let tmp = TempDir::new().unwrap();
            let primary = verified_mailbox(tmp.path());
            let older = tmp.path().join("storage.sqlite3.bak.20000101_000000");
            let middle = tmp.path().join("storage.sqlite3.bak.20000102_000000");
            let newest = tmp.path().join("storage.sqlite3.bak.20000103_000000");
            fs::write(&older, b"incomplete export evidence").unwrap();
            fs::copy(&primary, &middle).unwrap();
            fs::copy(&primary, &newest).unwrap();
            let guard =
                mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
            let pass = |byte_limit, publication| {
                let pending = [(&older, false), (&middle, false), (&newest, true)]
                    .into_iter()
                    .map(|(path, within_window)| PendingReclaim {
                        path: path.clone(),
                        metadata: fs::metadata(path).unwrap(),
                        historical: false,
                        within_window,
                    })
                    .collect();
                let mut budget = ReclaimBudget {
                    attempted: 0,
                    bytes: 0,
                    byte_limit,
                    publication,
                    deadline: None,
                    deadline_reached: false,
                };
                let mut report = RotateReport::default();
                reclaim_pending(&primary, pending, &guard, &mut budget, &mut report);
                report
            };
            // Only the refused oldest file is attempted, and the cursor stops on it.
            let refused = pass(0, None);
            assert_eq!(refused.failures.len(), 1);
            assert_eq!(refused.window_images_deleted, 0);
            fs::copy(&primary, &older).unwrap();
            let exhausted = PeriodicPublicationBudget {
                count,
                bytes: 0,
                projected: 0,
                count_limit: 6,
                byte_limit: u64::MAX,
            };
            let report = pass(u64::MAX, Some(exhausted));
            assert!(report.failures.is_empty(), "{:?}", report.failures);
            assert_eq!(report.deleted, 2 + window_deleted, "count={count}");
            assert_eq!(
                report.window_images_deleted, window_deleted,
                "count={count}"
            );
            assert_eq!(newest.exists(), window_deleted == 0, "count={count}");
        }
    }

    /// With the cursor on the older window image, its rotation puts the newest
    /// first, and here one deletion is all it takes to reopen publication.
    #[cfg(unix)]
    #[test]
    fn older_window_image_goes_first_whatever_the_cursor() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let older = tmp.path().join("storage.sqlite3.bak.20000101_000000");
        let newest = tmp.path().join("storage.sqlite3.bak.20000102_000000");
        fs::write(&older, b"incomplete export evidence").unwrap();
        fs::copy(&primary, &newest).unwrap();
        let guard = mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
        let pass = |within_window, byte_limit, publication| {
            let pending = [&older, &newest]
                .into_iter()
                .map(|path| PendingReclaim {
                    path: path.clone(),
                    metadata: fs::metadata(path).unwrap(),
                    historical: false,
                    within_window,
                })
                .collect();
            let mut budget = ReclaimBudget {
                attempted: 0,
                bytes: 0,
                byte_limit,
                publication,
                deadline: None,
                deadline_reached: false,
            };
            let mut report = RotateReport::default();
            reclaim_pending(&primary, pending, &guard, &mut budget, &mut report);
            report
        };
        // Only the refused older image is attempted, and the cursor stops on it.
        let refused = pass(false, 0, None);
        assert_eq!(refused.failures.len(), 1);
        assert!(older.exists() && newest.exists());
        fs::copy(&primary, &older).unwrap();
        let one_over = PeriodicPublicationBudget {
            count: 6,
            bytes: 0,
            projected: 0,
            count_limit: 6,
            byte_limit: u64::MAX,
        };
        let report = pass(true, u64::MAX, Some(one_over));
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.window_images_deleted, 1);
        assert!(!older.exists(), "the older image goes first");
        assert!(newest.exists(), "and that was enough to keep the newest");
    }

    /// br-zrvju: with time for one candidate per pass, a set of images that is
    /// always refused was reported as deferred work on every pass, and never
    /// got as far as the window behind it.
    #[cfg(unix)]
    #[test]
    fn refused_images_end_a_cycle_instead_of_deferring_every_pass() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let dated = |day| {
            tmp.path()
                .join(format!("storage.sqlite3.bak.2000010{day}_000000"))
        };
        let refused = [1, 2, 3].map(dated);
        for path in &refused {
            fs::write(path, b"incomplete export evidence").unwrap();
        }
        let window = [4, 5].map(dated);
        for path in &window {
            fs::copy(&primary, path).unwrap();
        }
        let guard = mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
        // The deadline has already passed, as after verifying a large pin.
        let pass = |images| {
            let pending = refused
                .iter()
                .map(|path| (path, false))
                .chain(window.iter().map(|path| (path, true)))
                .filter(|(path, _)| path.exists())
                .map(|(path, within_window)| PendingReclaim {
                    path: path.clone(),
                    metadata: fs::metadata(path).unwrap(),
                    historical: false,
                    within_window,
                })
                .collect();
            let mut budget = ReclaimBudget {
                attempted: 0,
                bytes: 0,
                byte_limit: u64::MAX,
                publication: Some(PeriodicPublicationBudget {
                    count: images,
                    bytes: 0,
                    projected: 0,
                    count_limit: 6,
                    byte_limit: u64::MAX,
                }),
                deadline: Some(Instant::now()),
                deadline_reached: false,
            };
            let mut report = RotateReport::default();
            reclaim_pending(&primary, pending, &guard, &mut budget, &mut report);
            assert_eq!(budget.attempted, 1, "{report:?}");
            report
        };
        let refused_source = |report: &RotateReport| {
            assert_eq!(report.failures.len(), 1, "{report:?}");
            assert_eq!(report.deleted, 0, "{report:?}");
            report.failures[0].source.clone()
        };

        // Every older image has its try, then the window gives up its oldest.
        for expected in &refused {
            let report = pass(6);
            assert_eq!(&refused_source(&report), expected);
            assert!(report.work_deferred(), "{report:?}");
        }
        let report = pass(6);
        assert_eq!((report.deleted, report.window_images_deleted), (1, 1));
        assert!(!window[0].exists() && window[1].exists());

        // Only refused images are left. The cycle that proves it ends.
        for (index, expected) in refused.iter().enumerate() {
            let report = pass(5);
            assert_eq!(&refused_source(&report), expected);
            assert_eq!(report.work_deferred(), index < 2, "{report:?}");
        }
        // They keep getting a turn, which is no longer unfinished work.
        for expected in &refused {
            let report = pass(5);
            assert_eq!(&refused_source(&report), expected);
            assert!(!report.work_deferred(), "{report:?}");
        }

        // An image that changed is unfinished work again, and is reclaimed.
        fs::copy(&primary, &refused[1]).unwrap();
        let report = pass(5);
        assert_eq!(refused_source(&report), refused[0]);
        assert!(report.work_deferred(), "{report:?}");
        assert_eq!(pass(5).deleted, 1);
        assert!(refused[0].exists() && !refused[1].exists() && refused[2].exists());
        assert!(window[1].exists());
    }

    /// br-zrvju: five images from before a rebuild filled the image limit. They
    /// can't be deleted, so automatic backups stopped for good.
    #[cfg(unix)]
    #[test]
    fn images_from_before_a_rebuild_do_not_hold_publication_slots() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let rewrite = |path: &Path, sql: &str| {
            let conn =
                mcp_agent_mail_db::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
            conn.execute_raw(sql).unwrap();
            conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
                .unwrap();
        };
        let earlier = (1..=5)
            .map(|day| {
                let path = tmp
                    .path()
                    .join(format!("storage.sqlite3.bak.2000010{day}_000000"));
                fs::copy(&primary, &path).unwrap();
                rewrite(
                    &path,
                    "INSERT INTO db_identity VALUES (0, 'before-the-rebuild')",
                );
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect::<Vec<_>>();
        rewrite(
            &primary,
            "INSERT INTO db_identity VALUES (0, 'after-the-rebuild')",
        );
        fs::copy(
            &primary,
            mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary),
        )
        .unwrap();
        mcp_agent_mail_db::snapshot::record_snapshot_metadata(&primary, 2_000_000_000_000_000)
            .unwrap();

        let footprint = periodic_backup_footprint(tmp.path(), &primary, 3).unwrap();
        assert_eq!(footprint.images, 1);
        let earlier_bytes: u64 = earlier.iter().map(|(_, bytes)| bytes.len() as u64).sum();
        assert_eq!(
            footprint.retained_bytes,
            earlier_bytes + fs::metadata(&primary).unwrap().len(),
            "they still count towards the byte limit"
        );
        admit_periodic_publication(tmp.path(), &primary, 3).unwrap();

        // This database's own images still fill the limit and are reclaimed.
        let mut images = vec![mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary)];
        for day in 1..=5 {
            let path = tmp
                .path()
                .join(format!("storage.sqlite3.bak.2001010{day}_000000"));
            fs::copy(&primary, &path).unwrap();
            images.push(path);
        }
        let footprint = periodic_backup_footprint(tmp.path(), &primary, 3).unwrap();
        assert_eq!(footprint.images, 6);
        assert!(footprint.publication_refused());
        // A directory lists its files in an order of its own.
        images.extend(earlier.iter().map(|(path, _)| path.clone()));
        assert_eq!(other_generation_images(&primary, &images, 6), 5);
        images.reverse();
        assert_eq!(other_generation_images(&primary, &images, 6), 5);
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            || rotate_storage_backups(tmp.path(), &primary, 3).unwrap(),
        );
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(!report.work_deferred());
        assert_eq!((report.deleted, report.window_images_deleted), (3, 0));
        admit_periodic_publication(tmp.path(), &primary, 3).unwrap();
        for (path, bytes) in earlier {
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }

    #[cfg(unix)]
    #[test]
    fn oversized_candidate_gets_a_turn_before_smaller_later_files() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let paths = [1, 2, 3].map(|day| {
            tmp.path()
                .join(format!("storage.sqlite3.bak.2000010{day}_000000"))
        });
        for (path, bytes) in paths.iter().zip([b"a".as_slice(), b"big", b"c"]) {
            fs::write(path, bytes).unwrap();
        }
        let guard = mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
        for expected in &paths[..2] {
            let pending = paths
                .iter()
                .map(|path| PendingReclaim {
                    path: path.clone(),
                    metadata: fs::metadata(path).unwrap(),
                    historical: false,
                    within_window: false,
                })
                .collect();
            let mut budget = ReclaimBudget {
                attempted: 0,
                bytes: 0,
                byte_limit: 2,
                publication: None,
                deadline: None,
                deadline_reached: false,
            };
            let mut report = RotateReport::default();
            reclaim_pending(&primary, pending, &guard, &mut budget, &mut report);
            assert_eq!(budget.attempted, 1);
            assert_eq!(report.failures.len(), 1);
            assert_eq!(&report.failures[0].source, expected);
            assert_eq!(report.bytes_retained(), 5);
            assert_eq!(report.deleted, 0, "invalid fixtures remain recoverable");
        }
    }

    #[cfg(unix)]
    #[test]
    fn exporter_parent_lease_refuses_public_rotation_without_losing_inventory() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        for day in 1..=3 {
            fs::write(
                tmp.path()
                    .join(format!("storage.sqlite3.corrupt-2000010{day}")),
                b"evidence",
            )
            .unwrap();
        }
        let exporter = fs::File::open(tmp.path()).unwrap();
        fs2::FileExt::try_lock_exclusive(&exporter).unwrap();
        let report = rotate_with_delete_off(tmp.path(), 1);
        assert!(report.admission_refused);
        assert_eq!(report.kept, 3);
        assert_eq!(report.bytes_retained(), 24);
        assert_eq!(report.evicted(), 0);
        assert_eq!(report.bytes_reclaimed, 0);
        assert!(!tmp.path().join("doctor").exists());
        assert!(
            !primary
                .with_file_name("storage.sqlite3.bak.authority.lock")
                .exists()
        );
        drop(exporter);
        let resumed = rotate_with_delete_off(tmp.path(), 1);
        assert!(!resumed.admission_refused);
        assert!(resumed.failures.is_empty(), "{:?}", resumed.failures);
        assert_eq!(resumed.staged, 2);
        assert_eq!(resumed.bytes_retained(), 24);
    }

    #[cfg(unix)]
    #[test]
    fn late_recovery_manifest_revokes_historical_candidate_admission() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        let directory = tmp
            .path()
            .join("doctor/reclaimable/rotation-20000101T000000Z");
        create_fixture_directory(&directory);
        let backup = directory.join("storage.sqlite3.bak.20000101_000000");
        fs::write(&backup, b"recoverable transaction payload").unwrap();
        assert_eq!(
            inspect_historical_backups(tmp.path(), &primary, MAX_INVENTORY_ENTRIES)
                .eligible
                .len(),
            1
        );
        revalidate_historical_directory(&primary, &backup).unwrap();
        fs::write(directory.join("manifest.json"), b"restore authority").unwrap();
        assert!(revalidate_historical_directory(&primary, &backup).is_err());
        let history = inspect_historical_backups(tmp.path(), &primary, MAX_INVENTORY_ENTRIES);
        assert!(history.eligible.is_empty());
        assert_eq!(history.protected.kept, 2);
        assert_eq!(
            fs::read(&backup).unwrap(),
            b"recoverable transaction payload"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_large_evidence_batch_keeps_its_bytes_but_not_the_candidate_budget_issue_437() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        fs::write(&primary, b"live mailbox sentinel").unwrap();
        let reclaimable = tmp.path().join("doctor/reclaimable");
        // Doctor's quarantine batch: many more files than the candidate budget.
        let evidence = reclaimable.join("startup-quarantine-locks-20000101");
        create_fixture_directory(evidence.join("nested"));
        let budget = 16;
        let locks = 4 * budget;
        for index in 0..locks {
            fs::write(
                evidence.join(format!("storage.sqlite3.lock.{index}")),
                b"lock",
            )
            .unwrap();
        }
        let incident = evidence.join("nested/storage.sqlite3.corrupt-evidence");
        fs::write(&incident, b"incident evidence").unwrap();
        let rotation = reclaimable.join("rotation-20000101T000000Z");
        create_fixture_directory(&rotation);
        let backup = rotation.join("storage.sqlite3.bak.20000101_000000");
        fs::write(&backup, b"historical image").unwrap();

        let history = inspect_historical_backups(tmp.path(), &primary, budget);
        assert!(!history.incomplete, "{:?}", history.failures);
        assert_eq!(history.eligible.len(), 1, "the rotation candidate is found");
        assert_eq!(history.eligible[0].0, backup);
        let evidence_bytes = (locks * b"lock".len() + b"incident evidence".len()) as u64;
        assert_eq!(history.protected.kept, locks + 1);
        assert_eq!(history.protected.bytes_kept, evidence_bytes);
        assert_eq!(
            history.bytes,
            evidence_bytes + b"historical image".len() as u64
        );
        periodic_publication_budget(tmp.path(), &primary, 3, budget)
            .unwrap()
            .admit()
            .unwrap();

        // Evidence bytes still count against the publication byte budget.
        fs::File::options()
            .write(true)
            .open(&incident)
            .unwrap()
            .set_len(PERIODIC_BYTES_FLOOR + 1)
            .unwrap();
        let error = periodic_publication_budget(tmp.path(), &primary, 3, budget)
            .unwrap()
            .admit()
            .unwrap_err();
        assert!(periodic_publication_budget_exhausted(&error), "{error}");

        // Rotation directories still spend the candidate budget.
        for index in 0..budget {
            fs::create_dir(reclaimable.join(format!("rotation-20000101T000000Z-{}", index + 10)))
                .unwrap();
        }
        let history = inspect_historical_backups(tmp.path(), &primary, budget);
        assert!(history.incomplete);
        assert!(
            history.failures[0]
                .error
                .contains("reclaimable inventory entry budget exhausted"),
            "{:?}",
            history.failures
        );
        assert_eq!(fs::read(&backup).unwrap(), b"historical image");
    }

    #[test]
    fn no_delete_cycles_stop_publication_without_destroying_evidence() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        fs::write(
            mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary),
            b"current",
        )
        .unwrap();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || {
                // Each completed iteration publishes exactly one generation, so
                // `cycle` is also the number of publications admitted so far.
                for cycle in 0..720 {
                    if admit_periodic_publication(tmp.path(), &primary, 3).is_err() {
                        assert_eq!(cycle, 5);
                        return;
                    }
                    fs::write(
                        tmp.path()
                            .join(format!("storage.sqlite3.bak.20000101_0000{cycle:02}")),
                        b"retained",
                    )
                    .unwrap();
                    let report = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
                    assert_eq!(report.deleted, 0);
                    assert_eq!(report.failures.len(), 0);
                }
                panic!("move-only rotation must not permit endless publication");
            },
        );
        assert_eq!(
            fs::read(mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary)).unwrap(),
            b"current"
        );
    }

    #[cfg(unix)]
    #[test]
    fn periodic_reclamation_refuses_busy_authority_and_unverified_replacement() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let old = tmp.path().join("storage.sqlite3.bak.20000101_000000");
        fs::write(&old, b"old recovery evidence").unwrap();
        let guard = mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
        std::thread::scope(|scope| {
            assert!(
                scope
                    .spawn(|| {
                        let report = rotate_storage_backups(tmp.path(), &primary, 1).unwrap();
                        assert_eq!(report.deleted, 0);
                        assert!(report.bytes_retained() >= 21);
                        !report.failures.is_empty()
                    })
                    .join()
                    .unwrap()
            );
        });
        // External corruption of the pinned bytes must invalidate reclamation,
        // even when the metadata sidecar and admission lock have not changed.
        fs::write(
            mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary),
            b"corrupt",
        )
        .unwrap();
        assert!(
            guard
                .delete_superseded_generation(&primary, &old, &fs::metadata(&old).unwrap())
                .is_err()
        );
        assert_eq!(fs::read(old).unwrap(), b"old recovery evidence");
    }

    #[cfg(unix)]
    #[test]
    fn retention_with_nothing_to_evict_leaves_snapshot_authority_alone() {
        // Retention follows every automatic backup attempt, so it runs on each
        // quick guard cycle. When the inventory fits the resident window, a pass
        // must not take exclusive snapshot authority: selecting the pin
        // re-verifies the whole backup, and is refused while another holder
        // (a restore, a publisher, or another retention pass) has it.
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let previous = tmp.path().join("storage.sqlite3.bak.20000101_000000");
        fs::copy(&primary, &previous).unwrap();
        let rotate_while_held = |keep: usize| {
            let holder =
                mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
            let report = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                            &[],
                            || rotate_storage_backups(tmp.path(), &primary, keep).unwrap(),
                        )
                    })
                    .join()
                    .unwrap()
            });
            drop(holder);
            report
        };
        let idle = rotate_while_held(3);
        assert!(!idle.admission_refused, "{:?}", idle.failures);
        assert!(idle.failures.is_empty(), "{:?}", idle.failures);
        assert_eq!(idle.kept, 2);
        assert_eq!(idle.evicted(), 0);
        // A real candidate still needs authority, so it waits for the holder.
        let contended = rotate_while_held(1);
        assert!(contended.admission_refused);
        assert_eq!(contended.evicted(), 0);
        assert!(previous.exists());
    }

    #[cfg(unix)]
    #[test]
    fn periodic_reclamation_leaves_operator_exports_and_wal_copies_in_place() {
        // Only strict periodic generations are reclaimable. Under the default
        // policy and the delete opt-in, manual exports and WAL backup copies
        // beyond the window are neither refused deletions on every pass nor
        // moved into staging, where they would count against the budget.
        let policies: [&[(&str, &str)]; 2] = [&[], &[("AM_BACKUP_ROTATION_DELETE", "true")]];
        for policy in policies {
            let tmp = TempDir::new().unwrap();
            let primary = verified_mailbox(tmp.path());
            let mut operator_files = Vec::new();
            for day in 1..=4 {
                for name in [
                    format!("storage.sqlite3.manual-backup-2000010{day}_000000"),
                    format!("storage.sqlite3-wal.bak.2000010{day}_000000"),
                ] {
                    let path = tmp.path().join(name);
                    fs::write(&path, b"operator evidence").unwrap();
                    operator_files.push(path);
                }
            }
            let rotate = |keep: usize| {
                mcp_agent_mail_core::config::with_process_env_overrides_for_test(policy, || {
                    rotate_storage_backups(tmp.path(), &primary, keep).unwrap()
                })
            };
            // The exact slot is the only periodic generation, so these files
            // do not fill the one-slot window and the pass has no candidates.
            let idle = rotate(1);
            assert!(idle.failures.is_empty(), "{policy:?}: {:?}", idle.failures);
            assert!(!idle.admission_refused, "{policy:?}");
            assert_eq!(idle.evicted(), 0, "{policy:?}");
            // A superseded periodic generation makes the pass run in full; the
            // operator files are still neither attempted nor moved.
            fs::copy(
                &primary,
                tmp.path().join("storage.sqlite3.bak.20000101_000000"),
            )
            .unwrap();
            let full = rotate(1);
            assert!(
                full.failures
                    .iter()
                    .all(|failure| !operator_files.contains(&failure.source)),
                "{policy:?}: {:?}",
                full.failures
            );
            for path in &operator_files {
                assert_eq!(fs::read(path).unwrap(), b"operator evidence", "{policy:?}");
            }
            assert!(!tmp.path().join("doctor").exists(), "{policy:?}");
        }
    }
    use std::io::Write;
    use std::thread::sleep;
    use std::time::Duration;
    use tempfile::TempDir;

    fn classify_backup_file(name: &str) -> Option<BackupKind> {
        super::classify_backup_file(
            std::ffi::OsStr::new("storage.sqlite3"),
            std::ffi::OsStr::new(name),
        )
    }

    fn touch(path: &Path, size: usize) {
        let mut f = fs::File::create(path).unwrap();
        if size > 0 {
            f.write_all(&vec![0u8; size]).unwrap();
        }
    }

    /// Rotate with the delete knob pinned off (the default). The env
    /// override map is process-global, so tests asserting quarantine
    /// behavior pin it explicitly rather than racing the opt-in test.
    fn rotate_with_delete_off(root: &Path, keep: usize) -> RotateReport {
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || rotate_storage_backups(root, &root.join("storage.sqlite3"), keep).expect("rotate"),
        )
    }

    #[cfg(unix)]
    #[test]
    fn rotation_coordination_preserves_partial_progress_when_authority_changes() {
        for replace_lock in [false, true] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let primary = root.join("storage.sqlite3");
            for day in 1..=3 {
                fs::write(
                    root.join(format!("storage.sqlite3.bak.2026010{day}_000000")),
                    b"retained backup contents",
                )
                .unwrap();
            }
            let metadata_path = mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary);
            let lock_path = root.join("storage.sqlite3.bak.authority.lock");
            let mut moves = Vec::new();
            let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("AM_BACKUP_ROTATION_DELETE", "0")],
                || {
                    rotate_storage_backups_with(
                        &root,
                        &primary,
                        1,
                        |source, directory, metadata| {
                            let destination = stage_backup_noreplace(source, directory, metadata)?;
                            moves.push((source.to_path_buf(), destination.clone()));
                            // Model an external actor that does not honor admission.
                            if replace_lock {
                                fs::rename(&lock_path, root.join("retained-authority.lock"))?;
                                fs::write(&lock_path, b"replacement authority evidence")?;
                            } else {
                                fs::write(&metadata_path, b"changed snapshot evidence")?;
                            }
                            Ok(destination)
                        },
                    )
                    .unwrap()
                },
            );
            assert_eq!(moves.len(), 1, "stale admission authorized a second move");
            assert_eq!(
                (
                    report.staged,
                    report.deleted,
                    report.kept,
                    report.unconfirmed_moves
                ),
                (0, 0, 2, 1)
            );
            assert_eq!(
                report.bytes_unconfirmed_moves,
                b"retained backup contents".len() as u64
            );
            assert!(report.admission_refused);
            assert_eq!(report.failures.len(), 1);
            assert!(report.failures[0].rename_completed);
            assert_eq!(
                report.failures[0].requested_destination.as_ref(),
                Some(&moves[0].1)
            );
            assert!(!moves[0].0.exists());
            assert_eq!(fs::read(&moves[0].1).unwrap(), b"retained backup contents");
            for day in [1, 3] {
                assert_eq!(
                    fs::read(root.join(format!("storage.sqlite3.bak.2026010{day}_000000")))
                        .unwrap(),
                    b"retained backup contents"
                );
            }
            let evidence = if replace_lock {
                &lock_path
            } else {
                &metadata_path
            };
            assert_ne!(fs::read(evidence).unwrap().len(), 0);
            if replace_lock {
                assert!(root.join("retained-authority.lock").is_file());
            } else {
                let resumed = rotate_with_delete_off(&root, 1);
                assert_eq!((resumed.kept, resumed.staged), (3, 0));
                assert_eq!(
                    fs::read(&metadata_path).unwrap(),
                    b"changed snapshot evidence"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn rotation_continues_after_a_refusal_before_any_namespace_mutation() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let primary = root.join("storage.sqlite3");
        let contents = b"retained backup contents";
        let paths =
            [1, 2, 3].map(|day| root.join(format!("storage.sqlite3.bak.2026010{day}_000000")));
        for path in &paths {
            fs::write(path, contents).unwrap();
        }
        let mut attempts = 0;
        let mut moved = None;
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || {
                rotate_storage_backups_with(&root, &primary, 1, |source, directory, metadata| {
                    attempts += 1;
                    if attempts == 1 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "injected refusal before rename",
                        ));
                    }
                    let destination = stage_backup_noreplace(source, directory, metadata)?;
                    moved = Some(destination.clone());
                    Ok(destination)
                })
                .unwrap()
            },
        );
        assert_eq!(attempts, 2);
        assert!(!report.admission_refused);
        assert_eq!(
            (report.staged, report.kept, report.unconfirmed_moves),
            (1, 2, 0)
        );
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].source, paths[1]);
        assert!(!report.failures[0].rename_completed);
        assert!(!report.failures[0].deletion_completed);
        assert!(!paths[0].exists());
        assert_eq!(fs::read(moved.unwrap()).unwrap(), contents);
        for path in &paths[1..] {
            assert_eq!(fs::read(path).unwrap(), contents);
        }
        assert_eq!(report.bytes_retained(), 3 * contents.len() as u64);
        assert_eq!(report.bytes_reclaimed, 0);
    }

    #[test]
    fn rotation_coordination_empty_inventory_does_not_create_authority() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("unrelated.txt"), b"untouched").unwrap();
        assert_eq!(rotate_with_delete_off(&root, 1), RotateReport::default());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(fs::read(root.join("unrelated.txt")).unwrap(), b"untouched");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn rotation_coordination_excludes_metadata_refresh_through_final_move() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let primary = root.join("storage.sqlite3");
        let conn =
            mcp_agent_mail_db::CanonicalDbConn::open_file(primary.to_str().unwrap()).unwrap();
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .unwrap();
        conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
            .unwrap();
        drop(conn);
        fs::copy(
            &primary,
            mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary),
        )
        .unwrap();
        let original = mcp_agent_mail_db::snapshot::record_snapshot_metadata(&primary, 41).unwrap();
        for day in 1..=2 {
            fs::write(
                root.join(format!("storage.sqlite3.bak.2026010{day}_000000")),
                b"older evidence",
            )
            .unwrap();
        }
        let mut observations = Vec::new();
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || {
                rotate_storage_backups_with(&root, &primary, 1, |source, directory, metadata| {
                    // The native publication API runs at each real move. It must
                    // not replace the metadata that selected this pass's pin.
                    observations.push(
                        mcp_agent_mail_db::snapshot::record_snapshot_metadata(&primary, 42)
                            .is_err(),
                    );
                    stage_backup_noreplace(source, directory, metadata)
                })
                .unwrap()
            },
        );
        assert_eq!(report.staged, 2);
        assert_eq!(
            observations,
            [true, true],
            "metadata changed during retention's eviction interval"
        );
        assert_eq!(
            mcp_agent_mail_db::snapshot::read_snapshot_metadata(&primary),
            Some(original)
        );
        assert_eq!(
            mcp_agent_mail_db::snapshot::record_snapshot_metadata(&primary, 43)
                .unwrap()
                .created_us,
            43
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn rotation_coordination_refuses_live_snapshot_owners_before_eviction() {
        use fs2::FileExt as _;
        #[cfg(unix)]
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
        for shared in [false, true] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let primary = root.join("storage.sqlite3");
            let older = root.join("storage.sqlite3.bak.20260101_000000");
            let newer = root.join("storage.sqlite3.bak.20260102_000000");
            fs::write(&older, b"old backup evidence").unwrap();
            fs::write(&newer, b"new backup evidence").unwrap();
            let lock_path = root.join("storage.sqlite3.bak.authority.lock");
            let mut options = fs::OpenOptions::new();
            options.create_new(true).read(true).write(true);
            #[cfg(unix)]
            options.mode(0o600);
            let owner = options.open(&lock_path).unwrap();
            #[cfg(unix)]
            let identity = |file: &fs::File| file.metadata().unwrap().ino();
            #[cfg(windows)]
            let identity =
                |file: &fs::File| mcp_agent_mail_core::disk::windows_file_identity(file).unwrap();
            let original_identity = identity(&owner);
            if shared {
                fs2::FileExt::lock_shared(&owner).unwrap();
            } else {
                owner.lock_exclusive().unwrap();
            }
            let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("AM_BACKUP_ROTATION_DELETE", "0")],
                || rotate_storage_backups(&root, &primary, 1),
            )
            .unwrap();
            drop(owner);
            assert!(
                !report.failures.is_empty(),
                "retention ignored a live snapshot owner: shared={shared}"
            );
            assert_eq!((report.deleted, report.staged, report.kept), (0, 0, 2));
            assert_eq!(report.bytes_retained(), 38);
            assert_eq!(fs::read(&older).unwrap(), b"old backup evidence");
            assert_eq!(fs::read(&newer).unwrap(), b"new backup evidence");
            assert!(
                !root.join("doctor").exists(),
                "busy admission created quarantine"
            );
            assert_eq!(
                identity(&fs::File::open(&lock_path).unwrap()),
                original_identity
            );
            let resumed = rotate_with_delete_off(&root, 1);
            assert_eq!((resumed.staged, resumed.kept), (1, 1));
            assert_eq!(
                identity(&fs::File::open(&lock_path).unwrap()),
                original_identity
            );
        }
    }

    #[test]
    fn classify_backup_file_matches_corrupt_variants() {
        assert_eq!(
            classify_backup_file("storage.sqlite3.corrupt-20260419_123456_789"),
            Some(BackupKind::Corrupt)
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3-wal.corrupt-20260419_123456_789"),
            Some(BackupKind::Corrupt)
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.corrupt-20260419_123456_789-shm"),
            Some(BackupKind::Corrupt)
        );
    }

    #[test]
    fn classify_backup_file_matches_reconstruct_variants() {
        assert_eq!(
            classify_backup_file("storage.sqlite3.reconstruct-failed-20260419_211115_221"),
            Some(BackupKind::Reconstruct)
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.reconstructing-20260419_222625_181"),
            Some(BackupKind::Reconstruct)
        );
    }

    #[test]
    fn classify_backup_file_matches_archive_reconcile_variants() {
        assert_eq!(
            classify_backup_file("storage.sqlite3.archive-reconcile-20260419_211310_125"),
            Some(BackupKind::ArchiveReconcile)
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.archive-reconcile-failed-20260330_022649_667"),
            Some(BackupKind::ArchiveReconcile)
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.archive-reconcile-restore-20260418_063252_498"),
            Some(BackupKind::ArchiveReconcile)
        );
    }

    #[test]
    fn classify_backup_file_refuses_live_db_and_codex_sidecar() {
        assert_eq!(classify_backup_file("storage.sqlite3"), None);
        assert_eq!(classify_backup_file("storage.sqlite3-wal"), None);
        assert_eq!(classify_backup_file("storage.sqlite3-shm"), None);
        assert_eq!(classify_backup_file("mailbox.sqlite3"), None);
        assert_eq!(classify_backup_file("storage.codex.sqlite3"), None);
        assert_eq!(classify_backup_file("storage.codex.sqlite3-wal"), None);
    }

    #[test]
    fn classify_backup_file_refuses_unrelated_files() {
        // Anything that isn't a storage.sqlite3-family backup is ignored.
        assert_eq!(classify_backup_file("random.txt"), None);
        assert_eq!(classify_backup_file("projects"), None);
        assert_eq!(classify_backup_file(".env"), None);
        assert_eq!(classify_backup_file("cline.mcp.json"), None);
    }

    #[test]
    fn classify_backup_file_matches_strict_bak_families_but_not_lookalikes() {
        // Published backup generations for the main database and its WAL/SHM
        // forensic families are recognized through the shared strict grammar.
        for name in [
            "storage.sqlite3.bak",
            "storage.sqlite3.bak.20260326_153504",
            "storage.sqlite3-wal.bak",
            "storage.sqlite3-wal.bak.20260326_153504",
            "storage.sqlite3-shm.bak",
            "storage.sqlite3-shm.bak.20260326_153504",
        ] {
            assert_eq!(
                classify_backup_file(name),
                Some(BackupKind::ManualBackup),
                "strict backup family should classify: {name}"
            );
        }
        assert_eq!(
            classify_backup_file("storage.sqlite3.bak.meta.json"),
            None,
            "the canonical verified-snapshot authority is active control state, not disposable backup material"
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.bak.20260326_153504.meta.json"),
            None,
            "metadata-like companions must never be rotated independently of a generation"
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.bak.stage.tmp"),
            None,
            "malformed backup lookalikes are not retention-owned"
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.bak-something"),
            None,
            "unpublished bak-prefix lookalikes are not owned backup generations"
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.manual-backup-20260402_232941"),
            Some(BackupKind::ManualBackup)
        );
        // False-positive guard: `backup-*` must NOT classify as a bak.
        // Previously an overly-broad `starts_with("bak")` would have matched
        // `backup-plan.txt` and caused rotation to delete it.
        assert_eq!(
            classify_backup_file("storage.sqlite3.backup-plan-2026"),
            None
        );
        assert_eq!(classify_backup_file("storage.sqlite3.backdoor-key"), None);
        assert_eq!(classify_backup_file("storage.sqlite3.bakers-list"), None);
    }

    #[test]
    fn classify_backup_file_matches_pre_migration_variants() {
        assert_eq!(
            classify_backup_file("storage.sqlite3.pre-migrate.20260324_040902.tmp.1122028"),
            Some(BackupKind::PreMigration)
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.pre-python-import-20260321T155158Z"),
            Some(BackupKind::PreMigration)
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.pre-acfs-import-20260312T174401Z.bak"),
            Some(BackupKind::PreMigration)
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.pre-reindex-20260312T174618Z.bak"),
            Some(BackupKind::PreMigration)
        );
        assert_eq!(
            classify_backup_file("storage.sqlite3.salvage-20260329_021721_188.sqlite3"),
            Some(BackupKind::Salvage)
        );
    }

    #[test]
    fn rotate_storage_backups_keeps_newest_n_per_kind() {
        let tmp = TempDir::new().unwrap();
        // Make 5 corrupt backups with staggered mtimes.
        for i in 0..5 {
            let path = tmp
                .path()
                .join(format!("storage.sqlite3.corrupt-20260419_12000{i}_000"));
            touch(&path, 100);
            // Bump mtime ordering so "i" is the oldest, "4" is the newest.
            sleep(Duration::from_millis(5));
        }
        // And 2 reconstruct-failed — both should survive with keep=3.
        for i in 0..2 {
            let path = tmp.path().join(format!(
                "storage.sqlite3.reconstruct-failed-20260419_13000{i}_000"
            ));
            touch(&path, 50);
            sleep(Duration::from_millis(5));
        }
        // An unrelated file that must be left alone.
        touch(&tmp.path().join("do-not-touch.txt"), 7);

        let report = rotate_with_delete_off(tmp.path(), 3);

        assert_eq!(report.staged, 2, "expected 2 oldest corrupts staged");
        assert_eq!(report.deleted, 0, "nothing hard-deleted without opt-in");
        assert_eq!(report.kept, 3 + 2, "3 corrupts + 2 reconstructs kept");
        assert!(report.bytes_staged > 0);
        assert_eq!(report.bytes_deleted, 0);
        assert_eq!(report.unconfirmed_moves, 0);
        assert_eq!(report.failures, Vec::new());

        // Unrelated file intact.
        assert!(tmp.path().join("do-not-touch.txt").exists());

        // 3 corrupt files remain; which ones? The 3 newest (2, 3, 4).
        let mut remaining_corrupt: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| classify_backup_file(n) == Some(BackupKind::Corrupt))
            .collect();
        remaining_corrupt.sort();
        assert_eq!(remaining_corrupt.len(), 3);
    }

    #[test]
    fn rotation_pins_the_metadata_authorized_backup_generation() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let archive = root.join("archive");
        let database_dir = root.join("database");
        fs::create_dir(&database_dir).unwrap();
        let primary = database_dir.join("custom-mail.db");
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(primary.to_str().unwrap())
            .expect("open mailbox fixture");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("initialize mailbox schema");
        conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE);", &[])
            .expect("checkpoint mailbox fixture");
        drop(conn);
        let exact = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
        fs::copy(&primary, &exact).expect("copy verified exact backup");
        mcp_agent_mail_db::snapshot::record_snapshot_metadata(&primary, 42)
            .expect("record verified authority");
        let pinned = database_dir.join("custom-mail.db.bak.20260101_000000");
        fs::rename(&exact, &pinned).expect("rotate verified bytes");
        sleep(Duration::from_millis(5));
        touch(&database_dir.join("custom-mail.db.bak.20260102_000000"), 13);
        sleep(Duration::from_millis(5));
        touch(&database_dir.join("custom-mail.db.bak.20260103_000000"), 17);

        assert_eq!(inspect_storage_backups(&primary).unwrap().artifact_count, 3);
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || rotate_storage_backups(&archive, &primary, 1).unwrap(),
        );

        assert!(
            pinned.is_file(),
            "the verified hash source must remain live"
        );
        assert!(
            mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary).is_file(),
            "canonical snapshot authority must never enter rotation"
        );
        assert_eq!(report.staged, 1);
        assert_eq!(report.kept, 2, "newest plus verified generation are kept");
        assert_eq!(inspect_storage_backups(&primary).unwrap().artifact_count, 2);
        assert_eq!(
            quarantined_names(&archive),
            ["custom-mail.db.bak.20260102_000000"]
        );
        assert_eq!(
            mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).as_deref(),
            Some(pinned.as_path())
        );
    }

    #[test]
    fn occupied_unresolvable_snapshot_metadata_parks_manual_backup_rotation() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        touch(&primary, 32);
        let metadata = mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary);
        fs::write(&metadata, b"untrusted snapshot authority").unwrap();
        let backups = [
            tmp.path().join("storage.sqlite3.bak.20260101_000000"),
            tmp.path().join("storage.sqlite3.bak.20260102_000000"),
            tmp.path().join("storage.sqlite3.bak.20260103_000000"),
        ];
        for path in &backups {
            touch(path, 11);
            sleep(Duration::from_millis(5));
        }

        let report = rotate_with_delete_off(tmp.path(), 1);

        assert_eq!(report.staged, 0);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept, backups.len());
        assert_eq!(
            fs::read(&metadata).unwrap(),
            b"untrusted snapshot authority"
        );
        for path in backups {
            assert!(path.is_file());
        }
    }

    #[test]
    fn rotation_prefers_logical_generation_over_copied_mtime() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("custom.db");
        let newest = tmp.path().join("custom.db.bak.20260103_000000");
        let older = tmp.path().join("custom.db.bak.20260102_000000");
        let collision = tmp.path().join("custom.db.bak.20260103_000000-01");
        for (path, seconds) in [(&newest, 1), (&older, 3), (&collision, 2)] {
            touch(path, 17);
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
                )
                .unwrap();
        }
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || rotate_storage_backups(tmp.path(), &primary, 1).unwrap(),
        );
        assert_eq!(report.staged, 2);
        assert!(
            collision.is_file(),
            "latest logical generation and collision must survive"
        );
        assert!(!older.exists());
        assert!(!newest.exists());
    }

    #[test]
    fn rotation_breaks_equal_generation_ties_by_raw_path() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("custom.db");
        let main = tmp.path().join("custom.db.bak.20260103_000000");
        let wal = tmp.path().join("custom.db-wal.bak.20260103_000000");
        touch(&main, 11);
        touch(&wal, 13);
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || rotate_storage_backups(tmp.path(), &primary, 1).unwrap(),
        );
        assert_eq!(report.staged, 1);
        assert!(
            wal.is_file(),
            "equal generations use ascending raw path order"
        );
        assert!(!main.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rotation_preserves_database_basename_without_aliasing() {
        use std::ffi::{OsStr, OsString};
        use std::os::unix::ffi::OsStringExt;
        let tmp = TempDir::new().unwrap();
        let name = OsString::from_vec(b"mail-\xff.db".to_vec());
        let alias_name = OsStr::new("mail-�.db.bak.20260101_000000");
        let mut raw_backup = name.clone();
        raw_backup.push(".bak.20260101_000000");
        assert_eq!(
            super::classify_backup_file(&name, &raw_backup),
            Some(BackupKind::ManualBackup)
        );
        assert_eq!(super::classify_backup_file(&name, alias_name), None);

        // APFS refuses invalid UTF-8 path creation. Keep the byte-level
        // classifier checks above and use an encodable basename for rotation.
        #[cfg(target_os = "macos")]
        let name = OsString::from("mail-郵.db");
        let primary = tmp.path().join(&name);
        let mut old_name = name.clone();
        old_name.push(".bak.20260101_000000");
        let mut new_name = name;
        new_name.push(".bak.20260102_000000");
        touch(&tmp.path().join(&old_name), 11);
        touch(&tmp.path().join(&new_name), 13);
        let alias = tmp.path().join(alias_name);
        touch(&alias, 19);
        assert_eq!(
            inspect_storage_backups(&primary).unwrap().resident_bytes,
            24
        );
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || rotate_storage_backups(tmp.path(), &primary, 1).unwrap(),
        );
        assert_eq!(report.staged, 1);
        assert!(tmp.path().join(new_name).is_file());
        assert_eq!(fs::read(alias).unwrap(), vec![0; 19]);
    }

    #[test]
    fn rotate_storage_backups_does_not_remove_live_state() {
        let tmp = TempDir::new().unwrap();
        touch(&tmp.path().join("storage.sqlite3"), 1024);
        touch(&tmp.path().join("storage.sqlite3-wal"), 256);
        touch(&tmp.path().join("storage.sqlite3-shm"), 64);
        touch(&tmp.path().join("storage.codex.sqlite3"), 4096);

        let report = rotate_storage_backups(tmp.path(), &tmp.path().join("storage.sqlite3"), 3)
            .expect("rotate");
        assert_eq!(report.evicted(), 0);
        assert!(tmp.path().join("storage.sqlite3").exists());
        assert!(tmp.path().join("storage.sqlite3-wal").exists());
        assert!(tmp.path().join("storage.sqlite3-shm").exists());
        assert!(tmp.path().join("storage.codex.sqlite3").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rotate_storage_backups_ignores_backup_shaped_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("outside-evidence");
        let real_backup = tmp.path().join("storage.sqlite3.corrupt-real");
        let linked_backup = tmp.path().join("storage.sqlite3.corrupt-linked");
        touch(&target, 23);
        touch(&real_backup, 11);
        symlink(&target, &linked_backup).unwrap();

        let report = rotate_with_delete_off(tmp.path(), 1);
        assert_eq!(report.staged, 0);
        assert_eq!(report.kept, 1);
        assert!(real_backup.is_file());
        assert!(
            linked_backup
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(target).unwrap(), vec![0_u8; 23]);
    }

    #[test]
    fn rotate_storage_backups_on_missing_root_is_noop() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist");
        let report =
            rotate_storage_backups(&missing, &missing.join("storage.sqlite3"), 3).expect("rotate");
        assert_eq!(report.evicted(), 0);
        assert_eq!(report.kept, 0);
    }

    #[test]
    fn rotate_storage_backups_respects_min_keep_floor() {
        let tmp = TempDir::new().unwrap();
        for i in 0..5 {
            touch(
                &tmp.path()
                    .join(format!("storage.sqlite3.corrupt-20260419_12000{i}_000")),
                10,
            );
            sleep(Duration::from_millis(5));
        }
        // keep=0 should be clamped to MIN_KEEP_PER_KIND (=1)
        let report = rotate_with_delete_off(tmp.path(), 0);
        assert_eq!(report.kept, 1);
        assert_eq!(report.staged, 4);
        assert_eq!(report.deleted, 0);
    }

    /// Collect the file names inside the (single) `rotation-*` quarantine
    /// directory, or an empty vec when no quarantine dir exists yet.
    fn quarantined_names(storage_root: &Path) -> Vec<String> {
        let reclaimable = storage_root.join("doctor").join("reclaimable");
        let Ok(entries) = fs::read_dir(&reclaimable) else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for entry in entries.flatten() {
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                dir_name.starts_with("rotation-"),
                "unexpected entry in doctor/reclaimable: {dir_name}"
            );
            for file in fs::read_dir(entry.path()).unwrap().flatten() {
                names.push(file.file_name().to_string_lossy().into_owned());
            }
        }
        names.sort();
        names
    }

    #[test]
    fn rotate_storage_backups_stages_instead_of_deleting() {
        let tmp = TempDir::new().unwrap();
        for i in 0..5 {
            touch(
                &tmp.path()
                    .join(format!("storage.sqlite3.corrupt-20260419_12000{i}_000")),
                100,
            );
            sleep(Duration::from_millis(5));
        }

        let report = rotate_with_delete_off(tmp.path(), 3);
        assert_eq!(report.staged, 2);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.bytes_staged, 200);
        assert_eq!(report.bytes_deleted, 0);

        // The two oldest were moved out of the storage root, not deleted:
        // originals gone at the top level, contents intact in quarantine.
        assert!(
            !tmp.path()
                .join("storage.sqlite3.corrupt-20260419_120000_000")
                .exists()
        );
        assert!(
            !tmp.path()
                .join("storage.sqlite3.corrupt-20260419_120001_000")
                .exists()
        );
        let staged = quarantined_names(tmp.path());
        assert_eq!(
            staged,
            vec![
                "storage.sqlite3.corrupt-20260419_120000_000".to_string(),
                "storage.sqlite3.corrupt-20260419_120001_000".to_string(),
            ]
        );
        for name in &staged {
            let bytes = fs::metadata(
                tmp.path()
                    .join("doctor")
                    .join("reclaimable")
                    .join(quarantine_dir_name(tmp.path()))
                    .join(name),
            )
            .unwrap()
            .len();
            assert_eq!(bytes, 100, "staged file body must survive the move");
        }
    }

    #[test]
    fn unique_quarantine_directory_never_reuses_an_existing_rotation() {
        let tmp = TempDir::new().unwrap();
        let parent = tmp.path().join("doctor").join("reclaimable");

        let first = create_unique_quarantine_dir(&parent, "rotation-fixed").unwrap();
        touch(&first.path().join("storage.sqlite3.corrupt-same-name"), 17);
        let second = create_unique_quarantine_dir(&parent, "rotation-fixed").unwrap();

        assert_ne!(first.path(), second.path());
        assert_eq!(first.path().file_name().unwrap(), "rotation-fixed");
        assert_eq!(second.path().file_name().unwrap(), "rotation-fixed-1");
        assert_eq!(
            fs::read(first.path().join("storage.sqlite3.corrupt-same-name")).unwrap(),
            vec![0_u8; 17],
            "claiming a later rotation directory must not replace prior evidence"
        );
    }

    /// Name of the single `rotation-*` quarantine dir under
    /// `doctor/reclaimable/` (panics if there isn't exactly one).
    fn quarantine_dir_name(storage_root: &Path) -> String {
        let mut dirs: Vec<String> = fs::read_dir(storage_root.join("doctor").join("reclaimable"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            dirs.len(),
            1,
            "expected exactly one rotation quarantine dir"
        );
        dirs.pop().unwrap()
    }

    #[test]
    fn rotation_delete_optin_does_not_replace_snapshot_authority() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        let quarantine_path = |i| {
            tmp.path()
                .join(format!("storage.sqlite3.corrupt-20260419_12000{i}_000"))
        };
        for i in 0..3_u8 {
            fs::write(quarantine_path(i), [i; 10]).unwrap();
            sleep(Duration::from_millis(5));
        }

        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "1")],
            || rotate_storage_backups(tmp.path(), &primary, 1).expect("rotate"),
        );

        assert_eq!(report.staged, 0);
        assert!(!tmp.path().join("doctor").exists());
        assert_eq!(
            report.deleted, 0,
            "opt-in cannot replace verification authority"
        );
        assert_eq!(report.kept, 3);
        assert_eq!(report.bytes_deleted, 0);
        assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
        let refusal = &report.failures[0];
        assert_eq!(
            refusal.source,
            mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary)
        );
        assert!(refusal.error.contains("snapshot authority is unresolved"));
        assert!(!refusal.rename_completed);
        assert!(!refusal.deletion_completed);
        assert_eq!(refusal.requested_destination, None);
        for i in 0..3_u8 {
            assert_eq!(fs::read(quarantine_path(i)).unwrap(), [i; 10]);
        }
    }

    #[test]
    fn rotation_skips_archive_reconcile_backups() {
        let tmp = TempDir::new().unwrap();
        // Well past keep=1, but archive-reconcile snapshots are owned by the
        // recovery-retention reclaim planner — rotation must not touch them.
        for i in 0..4 {
            touch(
                &tmp.path().join(format!(
                    "storage.sqlite3.archive-reconcile-20260419_12000{i}_000"
                )),
                25,
            );
            sleep(Duration::from_millis(5));
        }

        let report = rotate_storage_backups(tmp.path(), &tmp.path().join("storage.sqlite3"), 1)
            .expect("rotate");
        assert_eq!(report.evicted(), 0);
        assert!(!report.per_kind.contains_key("archive_reconcile"));
        for i in 0..4 {
            assert!(
                tmp.path()
                    .join(format!(
                        "storage.sqlite3.archive-reconcile-20260419_12000{i}_000"
                    ))
                    .exists(),
                "archive-reconcile snapshot {i} must be left in place"
            );
        }
        assert!(!tmp.path().join("doctor").exists());
    }

    #[test]
    fn backup_inventory_excludes_live_database_and_reports_rotatable_bytes() {
        let tmp = TempDir::new().unwrap();
        touch(&tmp.path().join("storage.sqlite3"), 1_000);
        touch(
            &tmp.path()
                .join("storage.sqlite3.archive-reconcile-20260419_120000_000"),
            400,
        );
        touch(&tmp.path().join("unrelated.txt"), 600);

        let inventory =
            inspect_storage_backups(&tmp.path().join("storage.sqlite3")).expect("inventory");
        assert_eq!(inventory.artifact_count, 1);
        assert_eq!(inventory.resident_bytes, 400);
        assert_eq!(inventory.artifacts.len(), 1);
        assert!(
            inventory.artifacts[0]
                .path
                .ends_with("storage.sqlite3.archive-reconcile-20260419_120000_000")
        );
    }

    #[test]
    fn staging_preserves_a_destination_created_after_quarantine_claim() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("backup");
        let directory = RotationQuarantine::claim(&root.path().join("quarantine")).unwrap();
        fs::write(&source, b"source evidence").unwrap();
        let inventoried = fs::symlink_metadata(&source).unwrap();
        // The shared DB namespace tests additionally inject collisions at the
        // rename callback itself. This uses the actual production stage API.
        fs::write(directory.path().join("backup"), b"concurrent evidence").unwrap();
        let staged = stage_backup_noreplace(&source, &directory, &inventoried)
            .expect("retry the actual OS collision");
        assert_eq!(staged, directory.path().join("backup.1"));
        assert_eq!(
            fs::read(directory.path().join("backup")).unwrap(),
            b"concurrent evidence"
        );
        assert_eq!(fs::read(staged).unwrap(), b"source evidence");
        assert!(!source.exists());
    }

    #[cfg(unix)]
    #[test]
    fn staging_preserves_dangling_destination_symlink() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("backup");
        let directory = RotationQuarantine::claim(&root.path().join("quarantine")).unwrap();
        fs::write(&source, b"source evidence").unwrap();
        let inventoried = fs::symlink_metadata(&source).unwrap();
        let occupied = directory.path().join("backup");
        std::os::unix::fs::symlink("absent-target", &occupied).unwrap();
        let staged = stage_backup_noreplace(&source, &directory, &inventoried).unwrap();
        assert_eq!(staged, directory.path().join("backup.1"));
        assert!(
            fs::symlink_metadata(&occupied)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(occupied).unwrap(), Path::new("absent-target"));
        assert_eq!(fs::read(staged).unwrap(), b"source evidence");
    }

    #[test]
    fn staging_collision_budget_exhaustion_preserves_all_evidence() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("backup");
        let directory = RotationQuarantine::claim(&root.path().join("quarantine")).unwrap();
        fs::write(&source, b"source evidence").unwrap();
        let inventoried = fs::symlink_metadata(&source).unwrap();
        for suffix in 0..MAX_QUARANTINE_LEAF_ATTEMPTS {
            let leaf = if suffix == 0 {
                "backup".to_string()
            } else {
                format!("backup.{suffix}")
            };
            fs::write(directory.path().join(leaf), b"retained evidence").unwrap();
        }
        let error = stage_backup_noreplace(&source, &directory, &inventoried).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(error.to_string().contains("collision budget exhausted"));
        assert_eq!(fs::read(source).unwrap(), b"source evidence");
        let entries: Vec<_> = fs::read_dir(directory.path()).unwrap().collect();
        assert_eq!(entries.len(), MAX_QUARANTINE_LEAF_ATTEMPTS as usize);
        for entry in entries {
            assert_eq!(
                fs::read(entry.unwrap().path()).unwrap(),
                b"retained evidence"
            );
        }
    }

    #[test]
    fn staging_missing_destination_does_not_copy_or_remove_source() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("backup");
        fs::write(&source, b"source evidence").unwrap();
        let inventoried = fs::symlink_metadata(&source).unwrap();
        let directory = RotationQuarantine::claim(&root.path().join("quarantine")).unwrap();
        let retained = root.path().join("retained-quarantine");
        fs::rename(directory.path(), &retained).unwrap();
        assert!(stage_backup_noreplace(&source, &directory, &inventoried).is_err());
        assert_eq!(fs::read(source).unwrap(), b"source evidence");
        assert_eq!(fs::read_dir(retained).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn staging_rejects_a_source_replaced_by_a_symlink() {
        let root = TempDir::new().unwrap();
        let directory = RotationQuarantine::claim(&root.path().join("quarantine")).unwrap();
        let target = root.path().join("target");
        let source = root.path().join("backup");
        fs::write(&target, b"unrelated evidence").unwrap();
        std::os::unix::fs::symlink(&target, &source).unwrap();
        let inventoried = fs::symlink_metadata(&source).unwrap();
        assert!(stage_backup_noreplace(&source, &directory, &inventoried).is_err());
        assert!(
            fs::symlink_metadata(source)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(target).unwrap(), b"unrelated evidence");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn staging_collision_suffix_preserves_raw_filename_bytes() {
        let root = TempDir::new().unwrap();
        let directory = RotationQuarantine::claim(&root.path().join("quarantine")).unwrap();
        #[cfg(not(target_os = "macos"))]
        let name = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(b"backup-\xff".to_vec())
        };
        // APFS requires valid UTF-8 while still allowing multibyte names.
        #[cfg(target_os = "macos")]
        let name = std::ffi::OsString::from("backup-郵");
        let source = root.path().join(&name);
        fs::write(&source, b"source").unwrap();
        let inventoried = fs::symlink_metadata(&source).unwrap();
        fs::write(directory.path().join(&name), b"existing").unwrap();
        let staged = stage_backup_noreplace(&source, &directory, &inventoried).unwrap();
        let mut suffixed = name.clone();
        suffixed.push(".1");
        assert_eq!(staged, directory.path().join(suffixed));
        assert_eq!(fs::read(directory.path().join(name)).unwrap(), b"existing");
        assert_eq!(fs::read(staged).unwrap(), b"source");
    }

    #[cfg(unix)]
    fn ordered_backup_pair(root: &Path) -> (PathBuf, PathBuf) {
        let old = root.join("storage.sqlite3.corrupt-old");
        let new = root.join("storage.sqlite3.corrupt-new");
        for (path, seconds) in [(&old, 1), (&new, 2)] {
            fs::write(path, b"original").unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
                )
                .unwrap();
        }
        (old, new)
    }

    #[cfg(unix)]
    #[test]
    fn rotation_rejects_symlinked_quarantine_ancestors_without_touching_outside_files() {
        let root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let (old, new) = ordered_backup_pair(root.path());
        std::os::unix::fs::symlink(outside.path(), root.path().join("doctor")).unwrap();
        let report = rotate_with_delete_off(root.path(), 1);
        assert_eq!(report.kept, 2);
        assert_eq!(report.staged, 0);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.unconfirmed_moves, 0);
        assert_eq!(report.failures.len(), 1);
        assert!(!report.failures[0].rename_completed);
        assert_eq!(fs::read(old).unwrap(), b"original");
        assert_eq!(fs::read(new).unwrap(), b"original");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn rotation_rejects_same_size_same_mtime_replacement_after_inventory() {
        let root = TempDir::new().unwrap();
        let (old, new) = ordered_backup_pair(root.path());
        let retained = root.path().join("retained-original");
        let mut attempts = 0;
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || {
                rotate_storage_backups_with(
                    root.path(),
                    &root.path().join("storage.sqlite3"),
                    1,
                    |source, directory, metadata| {
                        attempts += 1;
                        assert_eq!(source, old);
                        fs::rename(source, &retained).unwrap();
                        fs::write(source, b"replaced").unwrap();
                        fs::File::options()
                            .write(true)
                            .open(source)
                            .unwrap()
                            .set_times(
                                fs::FileTimes::new().set_modified(metadata.modified().unwrap()),
                            )
                            .unwrap();
                        stage_backup_noreplace(source, directory, metadata)
                    },
                )
                .unwrap()
            },
        );
        assert_eq!(attempts, 1);
        assert_eq!(report.kept, 2);
        assert_eq!(report.staged, 0);
        assert_eq!(report.unconfirmed_moves, 0);
        assert_eq!(report.failures.len(), 1);
        assert!(!report.failures[0].rename_completed);
        assert!(report.failures[0].requested_destination.is_none());
        assert_eq!(fs::read(old).unwrap(), b"replaced");
        assert_eq!(fs::read(retained).unwrap(), b"original");
        assert_eq!(fs::read(new).unwrap(), b"original");
        assert_eq!(quarantined_names(root.path()), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn rotation_refuses_a_backup_hardlinked_to_the_live_mailbox() {
        let root = TempDir::new().unwrap();
        let primary = root.path().join("storage.sqlite3");
        fs::write(&primary, b"live mailbox state").unwrap();
        let alias = root.path().join("storage.sqlite3.corrupt-old");
        fs::hard_link(&primary, &alias).unwrap();
        fs::File::options()
            .write(true)
            .open(&alias)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            )
            .unwrap();
        let newest = root.path().join("storage.sqlite3.corrupt-new");
        fs::write(&newest, b"newest backup").unwrap();
        let report = rotate_with_delete_off(root.path(), 1);
        assert_eq!(report.kept, 2);
        assert_eq!(report.staged, 0);
        assert_eq!(report.unconfirmed_moves, 0);
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].error.contains("single-link"));
        assert_eq!(fs::read(primary).unwrap(), b"live mailbox state");
        assert_eq!(fs::read(alias).unwrap(), b"live mailbox state");
        assert_eq!(fs::read(newest).unwrap(), b"newest backup");
    }

    #[cfg(unix)]
    #[test]
    fn rotation_retains_the_claimed_quarantine_across_dispatch() {
        let root = TempDir::new().unwrap();
        let (old, new) = ordered_backup_pair(root.path());
        let retained = root.path().join("retained-quarantine");
        let mut requested = None;
        let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "0")],
            || {
                rotate_storage_backups_with(
                    root.path(),
                    &root.path().join("storage.sqlite3"),
                    1,
                    |source, directory, metadata| {
                        let replacement = directory.path().to_path_buf();
                        fs::rename(&replacement, &retained).unwrap();
                        fs::create_dir(&replacement).unwrap();
                        fs::write(
                            replacement.join(source.file_name().unwrap()),
                            b"outside sentinel",
                        )
                        .unwrap();
                        requested = Some(replacement);
                        stage_backup_noreplace(source, directory, metadata)
                    },
                )
                .unwrap()
            },
        );
        assert_eq!(report.kept, 2);
        assert_eq!(report.staged, 0);
        assert_eq!(report.unconfirmed_moves, 0);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(fs::read(&old).unwrap(), b"original");
        assert_eq!(fs::read(new).unwrap(), b"original");
        assert_eq!(
            fs::read(requested.unwrap().join(old.file_name().unwrap())).unwrap(),
            b"outside sentinel"
        );
        assert_eq!(fs::read_dir(retained).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn rotation_creates_private_directories_and_preserves_existing_root_mode() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new().unwrap();
        let (old, new) = ordered_backup_pair(root.path());
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let report = rotate_with_delete_off(root.path(), 1);
        assert_eq!(report.staged, 1);
        assert_eq!(report.bytes_staged, 8);
        assert_eq!(report.failures, Vec::new());
        assert_eq!(report.unconfirmed_moves, 0);
        let doctor = root.path().join("doctor");
        let reclaimable = doctor.join("reclaimable");
        let quarantine = reclaimable.join(quarantine_dir_name(root.path()));
        for directory in [&doctor, &reclaimable, &quarantine] {
            assert_eq!(
                fs::metadata(directory).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        assert_eq!(
            fs::metadata(root.path()).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!old.exists());
        assert_eq!(
            fs::read(quarantine.join(old.file_name().unwrap())).unwrap(),
            b"original"
        );
        assert_eq!(fs::read(new).unwrap(), b"original");
    }

    #[test]
    fn incomplete_operations_never_claim_retained_or_reclaimed_bytes_twice() {
        let mut summary = RotateKindSummary::default();
        let refused = RotationFailure::from_error(
            Path::new("source"),
            &std::io::Error::other("refused before rename"),
        );
        assert!(!refused.rename_completed);
        summary.record_failure(&refused, 7);
        let completed = RotationFailure {
            source: PathBuf::from("source"),
            rename_completed: true,
            deletion_completed: false,
            reader_inventory_incomplete: false,
            requested_destination: Some(PathBuf::from("quarantine/source")),
            error: "post-move validation failure".to_string(),
        };
        summary.record_failure(&completed, 11);
        let unconfirmed_unlink = RotationFailure {
            source: PathBuf::from("deleted-source"),
            rename_completed: false,
            deletion_completed: true,
            reader_inventory_incomplete: true,
            requested_destination: None,
            error: "unlink completed; directory sync failed".to_string(),
        };
        summary.record_failure(&unconfirmed_unlink, 13);
        assert_eq!(summary.kept, 1);
        assert_eq!(summary.bytes_kept, 7);
        assert_eq!(summary.staged, 0);
        assert_eq!(summary.deleted, 0);
        assert_eq!(summary.bytes_staged, 0);
        assert_eq!(summary.unconfirmed_moves, 1);
        assert_eq!(summary.bytes_unconfirmed_moves, 11);
        assert_eq!(summary.unconfirmed_deletions, 1);
        assert_eq!(summary.bytes_unconfirmed_deletions, 13);
        assert_eq!(summary.unlinks_with_unobserved_readers, 1);
        assert_eq!(summary.bytes_unlinked_with_unobserved_readers, 13);
        let mut report = RotateReport::default();
        report.add_kind(BackupKind::ManualBackup.label(), &summary);
        assert!(report.admission_refused);
        assert_eq!(report.evicted(), 0);
        assert_eq!(report.bytes_retained(), 18);
        assert_eq!(report.bytes_reclaimed, 0);
        assert_eq!(report.bytes_unconfirmed_deletions, 13);
        assert_eq!(report.unlinks_with_unobserved_readers, 1);
        assert_eq!(report.bytes_unlinked_with_unobserved_readers, 13);
        assert_eq!(report.per_kind[BackupKind::ManualBackup.label()], summary);
    }

    #[test]
    fn completed_namespace_failure_receipts_refuse_publication_admission() {
        // Receipt policy is distinct from the real post-rename/post-unlink
        // sync-fault tests in recovery_retention_namespace. An ordinary
        // refusal leaves capacity unchanged and must permit other candidates.
        for (rename_completed, deletion_completed, reader_inventory_incomplete) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let failure = RotationFailure {
                source: PathBuf::from("source"),
                rename_completed,
                deletion_completed,
                reader_inventory_incomplete,
                requested_destination: rename_completed.then(|| PathBuf::from("quarantine/source")),
                error: "namespace operation refused or durability unconfirmed".to_owned(),
            };
            let completed = rename_completed || deletion_completed;
            let mut report = RotateReport::default();
            report.record_failure(failure.clone());
            assert_eq!(report.admission_refused, completed);
            assert_eq!(report.failures.as_slice(), std::slice::from_ref(&failure));
            let mut summary = RotateKindSummary::default();
            summary.record_failure(&failure, 17);
            let mut aggregated = RotateReport::default();
            aggregated.add_kind(BackupKind::ManualBackup.label(), &summary);
            assert_eq!(aggregated.admission_refused, completed);
            assert_eq!(aggregated.kept, usize::from(!completed));
            assert_eq!(aggregated.unconfirmed_moves, usize::from(rename_completed));
            assert_eq!(
                aggregated.unconfirmed_deletions,
                usize::from(deletion_completed)
            );
            assert_eq!(aggregated.bytes_reclaimed, 0);
            assert_eq!(aggregated.evicted(), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn completed_failure_receipts_block_remaining_periodic_reclaims() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let paths = [1, 2].map(|day| {
            tmp.path()
                .join(format!("storage.sqlite3.bak.2000010{day}_000000"))
        });
        let original = fs::read(&primary).unwrap();
        for path in &paths {
            fs::copy(&primary, path).unwrap();
        }
        let guard = mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
        for rename_completed in [false, true] {
            let pending = paths
                .iter()
                .enumerate()
                .map(|(index, path)| PendingReclaim {
                    path: path.clone(),
                    metadata: fs::metadata(path).unwrap(),
                    historical: false,
                    within_window: index == 1,
                })
                .collect();
            let mut budget = ReclaimBudget {
                attempted: 0,
                bytes: 0,
                byte_limit: u64::MAX,
                publication: Some(PeriodicPublicationBudget {
                    count: 6,
                    bytes: 0,
                    projected: 0,
                    count_limit: 6,
                    byte_limit: u64::MAX,
                }),
                deadline: None,
                deadline_reached: false,
            };
            // Seed the report at the receipt boundary, without pretending to
            // reproduce a filesystem sync failure in this coordinator test.
            let mut report = RotateReport::default();
            report.record_failure(RotationFailure {
                source: tmp.path().join("earlier-candidate"),
                rename_completed,
                deletion_completed: !rename_completed,
                reader_inventory_incomplete: !rename_completed,
                requested_destination: rename_completed
                    .then(|| tmp.path().join("parked-candidate")),
                error: "namespace mutation completed; durability unconfirmed".to_owned(),
            });
            reclaim_pending(&primary, pending, &guard, &mut budget, &mut report);
            assert!(report.admission_refused);
            assert_eq!(budget.attempted, 0);
            assert_eq!(
                (report.deleted, report.kept, report.window_images_deleted),
                (0, 2, 0)
            );
            assert_eq!(report.bytes_retained(), 2 * original.len() as u64);
            assert_eq!(report.failures.len(), 1);
            assert_eq!(budget.publication.as_ref().unwrap().count, 6);
            for path in &paths {
                assert_eq!(fs::read(path).unwrap(), original);
            }
        }
    }

    #[test]
    fn completed_unlinks_distinguish_unobserved_readers_from_reclaimed_blocks() {
        let mut first = RotateKindSummary::default();
        first.record_deletion(11, Some(4096), false);
        // Even a supplied allocation estimate cannot be counted as reclaimed
        // when an unobserved reader may retain the inode after its unlink.
        first.record_deletion(17, Some(8192), true);
        let refused = RotationFailure::from_error(
            Path::new("still-present"),
            &std::io::Error::other("reader refusal before unlink"),
        );
        first.record_failure(&refused, 23);
        let mut second = RotateKindSummary::default();
        second.record_deletion(29, None, true);

        let mut report = RotateReport::default();
        report.add_kind(BackupKind::ManualBackup.label(), &first);
        report.add_kind(BackupKind::ManualBackup.label(), &second);
        assert_eq!(report.deleted, 3);
        assert_eq!(report.bytes_deleted, 57);
        assert_eq!(report.bytes_reclaimed, 4096);
        assert_eq!(report.unlinks_with_unobserved_readers, 2);
        assert_eq!(report.bytes_unlinked_with_unobserved_readers, 46);
        assert_eq!(report.kept, 1);
        assert_eq!(report.bytes_retained(), 23);
        assert_eq!(report.unconfirmed_deletions, 0);
        assert_eq!(report.bytes_unconfirmed_deletions, 0);
        let kind = &report.per_kind[BackupKind::ManualBackup.label()];
        assert_eq!(kind.deleted, report.deleted);
        assert_eq!(kind.bytes_deleted, report.bytes_deleted);
        assert_eq!(kind.bytes_reclaimed, report.bytes_reclaimed);
        assert_eq!(
            kind.unlinks_with_unobserved_readers,
            report.unlinks_with_unobserved_readers
        );
        assert_eq!(
            kind.bytes_unlinked_with_unobserved_readers,
            report.bytes_unlinked_with_unobserved_readers
        );
    }

    #[cfg(unix)]
    #[test]
    fn empty_directory_limit_defers_only_remaining_native_batches() {
        for count in [
            MAX_RECLAIM_DIRECTORIES_PER_PASS,
            MAX_RECLAIM_DIRECTORIES_PER_PASS + 1,
        ] {
            let tmp = TempDir::new().unwrap();
            let primary = tmp.path().join("storage.sqlite3");
            fs::write(&primary, b"live mailbox sentinel").unwrap();
            let reclaimable = tmp.path().join("doctor/reclaimable");
            create_fixture_directory(&reclaimable);
            let unknown = reclaimable.join("operator-empty-evidence");
            let recorded = reclaimable.join("rotation-20000101T000000Z");
            let nested = reclaimable.join("rotation-20000101T000000Z-1");
            create_fixture_directory(&unknown);
            create_fixture_directory(&recorded);
            fs::write(
                recorded.join("manifest.json"),
                b"recovery transaction evidence",
            )
            .unwrap();
            create_fixture_directory(nested.join("unfinished-stage"));
            for index in 0..count {
                create_fixture_directory(
                    reclaimable.join(format!("rotation-20000101T000000Z-{}", index + 10)),
                );
            }

            mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("AM_BACKUP_ROTATION_DELETE", "true")],
                || {
                    // Isolate the original item bound from elapsed time. The
                    // background deadline is covered by the spent-slice tests.
                    let report = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
                    assert!(report.failures.is_empty(), "{report:?}");
                    assert!(!report.inventory_incomplete);
                    assert!(!report.admission_refused);
                    assert_eq!(
                        report.empty_directories_deleted,
                        MAX_RECLAIM_DIRECTORIES_PER_PASS
                    );
                    assert_eq!(
                        report.work_deferred(),
                        count > MAX_RECLAIM_DIRECTORIES_PER_PASS,
                        "the last permitted removal is not itself deferred work: {report:?}"
                    );
                    assert_eq!(report.deleted, 0);
                    assert_eq!(report.bytes_reclaimed, 0);
                    assert_eq!(
                        fs::read_dir(&reclaimable).unwrap().count(),
                        count - MAX_RECLAIM_DIRECTORIES_PER_PASS + 3
                    );

                    let finished = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
                    assert!(finished.failures.is_empty(), "{finished:?}");
                    assert_eq!(
                        finished.empty_directories_deleted,
                        count - MAX_RECLAIM_DIRECTORIES_PER_PASS
                    );
                    assert!(
                        !finished.work_deferred(),
                        "protected and nonempty entries cannot keep continuation alive: {finished:?}"
                    );
                    assert_eq!(fs::read_dir(&reclaimable).unwrap().count(), 3);
                },
            );
            assert_eq!(fs::read(&primary).unwrap(), b"live mailbox sentinel");
            assert_eq!(
                fs::read(recorded.join("manifest.json")).unwrap(),
                b"recovery transaction evidence"
            );
            assert!(unknown.is_dir());
            assert!(nested.join("unfinished-stage").is_dir());
        }
    }

    #[cfg(unix)]
    #[test]
    fn expired_empty_directory_lookahead_preserves_continuation_after_progress() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let live = fs::read(&primary).unwrap();
        let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
        let reclaimable = tmp.path().join("doctor/reclaimable");
        for index in 0..MAX_RECLAIM_DIRECTORIES_PER_PASS {
            create_fixture_directory(
                reclaimable.join(format!("rotation-20000101T000000Z-{}", index + 1)),
            );
        }
        let guard = mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
        let mut remaining = MAX_RECLAIM_DIRECTORIES_PER_PASS;
        let mut first_unit = None;
        let mut report = RotateReport::default();
        reclaim_empty_rotation_directories(
            tmp.path(),
            MAX_INVENTORY_ENTRIES,
            &mut remaining,
            None,
            &mut first_unit,
            &mut report,
            |_| guard.revalidate(),
        )
        .unwrap();
        assert_eq!(remaining, 0);
        assert_eq!(
            report.empty_directories_deleted,
            MAX_RECLAIM_DIRECTORIES_PER_PASS
        );
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(!report.work_deferred());
        assert!(fs::read_dir(&reclaimable).unwrap().next().is_none());

        let recorded = reclaimable.join("rotation-20000101T000000Z");
        let empty = reclaimable.join("rotation-20000102T000000Z");
        create_fixture_directory(&recorded);
        fs::write(
            recorded.join("manifest.json"),
            b"retained recovery evidence",
        )
        .unwrap();
        create_fixture_directory(&empty);
        let mut admissions = 0;
        reclaim_empty_rotation_directories(
            tmp.path(),
            MAX_INVENTORY_ENTRIES,
            &mut remaining,
            Some(Instant::now()),
            &mut first_unit,
            &mut report,
            |_| {
                admissions += 1;
                guard.revalidate()
            },
        )
        .unwrap();
        assert_eq!(
            admissions, 0,
            "expired lookahead cannot reacquire deletion admission"
        );
        assert_eq!(remaining, 0);
        assert_eq!(
            report.empty_directories_deleted,
            MAX_RECLAIM_DIRECTORIES_PER_PASS
        );
        assert_eq!(
            report.budget_state,
            RotationBudgetState::DeadlineWithDeferredWork
        );
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(empty.is_dir());
        assert_eq!(fs::read_dir(&reclaimable).unwrap().count(), 2);
        drop(guard);

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            || {
                let finished = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
                assert!(finished.failures.is_empty(), "{finished:?}");
                assert_eq!(finished.empty_directories_deleted, 1);
                assert!(!finished.work_deferred());
                assert!(!empty.exists());
                assert_eq!(fs::read_dir(&reclaimable).unwrap().count(), 1);
            },
        );
        assert_eq!(
            fs::read(recorded.join("manifest.json")).unwrap(),
            b"retained recovery evidence"
        );
        assert_eq!(fs::read(&primary).unwrap(), live);
        assert_eq!(fs::read(backup).unwrap(), live);
    }

    #[cfg(unix)]
    #[test]
    fn spent_directory_limit_defers_a_batch_emptied_by_payload_reclamation() {
        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let live = fs::read(&primary).unwrap();
        let backup = mcp_agent_mail_db::snapshot::snapshot_bak_path(&primary);
        let metadata_path = mcp_agent_mail_db::snapshot::snapshot_meta_path(&primary);
        let metadata = fs::read(&metadata_path).unwrap();
        let newer = ["20010101_000000", "20010102_000000"].map(|generation| {
            let path = tmp.path().join(format!("storage.sqlite3.bak.{generation}"));
            fs::copy(&primary, &path).unwrap();
            path
        });
        let reclaimable = tmp.path().join("doctor/reclaimable");
        for index in 0..MAX_RECLAIM_DIRECTORIES_PER_PASS {
            create_fixture_directory(
                reclaimable.join(format!("rotation-20000101T000000Z-{}", index + 1)),
            );
        }
        let historical = reclaimable.join("rotation-19991231T235959Z");
        create_fixture_directory(&historical);
        let payload = historical.join("storage.sqlite3.bak.19990101_000000");
        fs::copy(&primary, &payload).unwrap();

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            || {
                let report = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
                assert!(report.failures.is_empty(), "{report:?}");
                assert!(!report.inventory_incomplete);
                assert!(!report.admission_refused);
                assert_eq!(
                    report.empty_directories_deleted,
                    MAX_RECLAIM_DIRECTORIES_PER_PASS
                );
                assert_eq!(
                    report.deleted, 1,
                    "the real historical payload is reclaimed"
                );
                assert!(!payload.exists());
                assert!(historical.is_dir());
                assert!(fs::read_dir(&historical).unwrap().next().is_none());
                assert!(
                    report.work_deferred(),
                    "the post-payload sweep must report the new empty batch despite its spent item budget"
                );
                assert_eq!(fs::read_dir(&reclaimable).unwrap().count(), 1);

                let finished = rotate_storage_backups(tmp.path(), &primary, 3).unwrap();
                assert!(finished.failures.is_empty(), "{finished:?}");
                assert_eq!(finished.empty_directories_deleted, 1);
                assert_eq!(finished.deleted, 0);
                assert!(!finished.work_deferred());
                assert!(!historical.exists());
                assert!(fs::read_dir(&reclaimable).unwrap().next().is_none());
            },
        );
        assert_eq!(fs::read(&primary).unwrap(), live);
        assert_eq!(fs::read(&backup).unwrap(), live);
        assert_eq!(fs::read(metadata_path).unwrap(), metadata);
        for path in newer {
            assert_eq!(fs::read(path).unwrap(), live);
        }
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn empty_rotation_backlog_drains_past_the_inventory_limit_without_losing_evidence() {
        let tmp = TempDir::new().unwrap();
        let primary = tmp.path().join("storage.sqlite3");
        fs::write(&primary, b"live mailbox sentinel").unwrap();
        let reclaimable = tmp.path().join("doctor/reclaimable");
        create_fixture_directory(&reclaimable);
        let unknown = reclaimable.join("operator-empty-evidence");
        let recorded = reclaimable.join("rotation-20000101T000000Z");
        let nested = reclaimable.join("rotation-20000101T000000Z-1");
        fs::create_dir(&unknown).unwrap();
        fs::create_dir(&recorded).unwrap();
        fs::write(
            recorded.join("manifest.json"),
            b"recovery transaction evidence",
        )
        .unwrap();
        create_fixture_directory(nested.join("unfinished-stage"));

        let budget = RotationWorkBudget {
            inventory_entries: 64,
            empty_directories: 8,
            ..RotationWorkBudget::strict(None)
        };
        let rotate = || {
            rotate_storage_backups_impl(
                tmp.path(),
                &primary,
                3,
                stage_backup_noreplace,
                None,
                budget,
                |_| {},
            )
            .unwrap()
        };
        let admit = || {
            periodic_publication_budget(tmp.path(), &primary, 3, budget.inventory_entries)?.admit()
        };

        // The first bounded sweep still leaves an incomplete inventory. A
        // cleanup that waits for a complete inventory can never make progress
        // on this real filesystem fixture, even though the directories are empty.
        let count = budget.inventory_entries + 2 * budget.empty_directories + 1;
        for index in 0..count {
            fs::create_dir(reclaimable.join(format!("rotation-20000101T000000Z-{}", index + 10)))
                .unwrap();
        }
        let protected = [&unknown, &recorded, &nested];
        let remaining = || {
            fs::read_dir(&reclaimable)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| !protected.contains(&path))
                .count()
        };
        assert_eq!(remaining(), count);
        let error = admit().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("reclaimable inventory entry budget exhausted"),
            "{error}"
        );
        assert!(!periodic_publication_budget_exhausted(&error));

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "false")],
            || {
                let report = rotate();
                assert!(report.inventory_incomplete);
                assert_eq!(
                    remaining(),
                    count,
                    "explicit false preserves empty directories"
                );
            },
        );
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            || {
                let authority =
                    mcp_agent_mail_db::snapshot::SnapshotRetentionGuard::acquire(&primary).unwrap();
                let report = rotate();
                assert!(report.admission_refused);
                assert_eq!(
                    remaining(),
                    count,
                    "busy snapshot authority excludes the empty sweep"
                );
                drop(authority);

                let mut previous = count;
                // Leave room for protected entries to consume inspection
                // work, while requiring a fixed bound and progress every pass.
                for pass in 0..=count.div_ceil(budget.empty_directories / 2) {
                    let report = rotate();
                    let current = remaining();
                    assert!(current < previous, "pass {pass}: {report:?}");
                    assert!(
                        previous - current <= budget.empty_directories,
                        "pass {pass} exceeded its combined directory-removal budget"
                    );
                    if pass == 0 {
                        assert!(report.inventory_incomplete);
                        assert!(report.admission_refused);
                    }
                    assert_eq!(report.empty_directories_deleted, previous - current);
                    assert_eq!(report.deleted, 0, "empty cleanup cannot claim file unlinks");
                    assert_eq!(report.bytes_reclaimed, 0);
                    assert_eq!(fs::read(&primary).unwrap(), b"live mailbox sentinel");
                    assert_eq!(
                        fs::read(recorded.join("manifest.json")).unwrap(),
                        b"recovery transaction evidence"
                    );
                    assert!(unknown.is_dir(), "operator evidence directory went missing");
                    assert!(
                        nested.join("unfinished-stage").is_dir(),
                        "unfinished recovery stage went missing"
                    );
                    if current == 0 {
                        admit()
                            .expect("drained empty history restores normal publication admission");
                        return;
                    }
                    previous = current;
                }
                panic!("bounded empty-directory sweeps did not drain the legacy backlog");
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn explicit_incident_deletion_preserves_live_readers_and_unverified_evidence() {
        use std::os::unix::fs::MetadataExt as _;

        let tmp = TempDir::new().unwrap();
        let primary = verified_mailbox(tmp.path());
        let live = fs::read(&primary).unwrap();
        let paths: Vec<_> = (1..=5)
            .map(|day| {
                tmp.path()
                    .join(format!("storage.sqlite3.corrupt-2000010{day}_000000"))
            })
            .collect();
        fs::hard_link(&primary, &paths[0]).unwrap();
        fs::copy(&primary, &paths[1]).unwrap();
        fs::write(&paths[2], b"incomplete incident evidence").unwrap();
        fs::copy(&primary, &paths[3]).unwrap();
        fs::copy(&primary, &paths[4]).unwrap();
        for (index, path) in paths.iter().enumerate() {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new().set_modified(
                        SystemTime::UNIX_EPOCH + Duration::from_secs(index as u64 + 1),
                    ),
                )
                .unwrap();
        }
        let reader = fs::File::open(&paths[1]).unwrap();
        let deletable = fs::metadata(&paths[3]).unwrap();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_BACKUP_ROTATION_DELETE", "true")],
            || {
                let report = rotate_storage_backups(tmp.path(), &primary, 1).unwrap();
                let incidents = &report.per_kind[BackupKind::Corrupt.label()];
                assert_eq!(incidents.deleted, 1, "{report:?}");
                assert_eq!(incidents.kept, 4);
                assert_eq!(report.bytes_deleted, deletable.len());
                assert_eq!(report.bytes_reclaimed, deletable.blocks() * 512);
                assert_eq!(report.failures.len(), 3);
                assert_eq!(fs::read(&paths[0]).unwrap(), live);
                assert_eq!(fs::read(&paths[1]).unwrap(), live);
                assert_eq!(
                    fs::read(&paths[2]).unwrap(),
                    b"incomplete incident evidence"
                );
                assert!(!paths[3].exists());
                assert_eq!(fs::read(&paths[4]).unwrap(), live);
                assert_eq!(fs::read(&primary).unwrap(), live);

                drop(reader);
                let resumed = rotate_storage_backups(tmp.path(), &primary, 1).unwrap();
                assert_eq!(resumed.per_kind[BackupKind::Corrupt.label()].deleted, 1);
                assert!(
                    !paths[1].exists(),
                    "reader release permits verified reclamation"
                );
                assert_eq!(fs::read(&paths[0]).unwrap(), live);
                assert_eq!(
                    fs::read(&paths[2]).unwrap(),
                    b"incomplete incident evidence"
                );
                assert_eq!(fs::read(&primary).unwrap(), live);
                assert!(
                    mcp_agent_mail_db::snapshot::verified_snapshot_source_path(&primary).is_some()
                );
            },
        );
    }
}
