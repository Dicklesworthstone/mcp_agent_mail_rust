//! Reconstruct missing or incompletely renewed ACTIVE reservation artifacts.
//!
//! Missing files use create-only publication. An existing generation-stamped
//! artifact can advance its expiry or a durable intent revision, with matching
//! owner, creation and live database authority. Ordinary writers and repair hold the
//! same publication fence and project locks; a published terminal release or
//! newer revision or expiry always wins. Reusable digest aliases are never written.
//! Transient failures retain bounded ID-only retry debt, independently of the
//! finite discovery round. Retrying never restores a captured ACTIVE payload.

mod retry;

use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use asupersync::{Cx, Outcome};
use fastmcp_core::block_on;
use git2::{ObjectType, Oid, Repository};
use mcp_agent_mail_core::{Config, reservation_artifact::reservation_artifact_filename};
use mcp_agent_mail_db::{DbConn, DbError, DbPool, FileReservationRow, corruption_circuit_breaker};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::agent_reconcile::{committed_artifact_in, head_tree, read_artifact};
use super::{CommittedDirectories, ReservationArchiveState, reservation_artifact_state};
use retry::RetryQueue;

const IDS_PER_PASS: i64 = 32;
const DISCOVERY_ROWS_PER_PASS: usize = 128;
const WRITES_PER_PASS: usize = 4;
const SOURCE_BYTES: i64 = 32 * 1024;
const ARTIFACT_BYTES: usize = 128 * 1024;
const GRANT_GRACE_US: i64 = 30 * 1_000_000;
const PROGRESS_FILE: &str = "active-reservation-reconcile.json";
const MAX_PROGRESS_BYTES: u64 = 4096;
/// How far in the future a recorded progress time may lie and still count:
/// beyond it the clock moved backwards, and a future time must not read as
/// recent progress (or survive the max-merge) indefinitely.
pub const PROGRESS_CLOCK_SKEW_US: i64 = 60 * 1_000_000;

/// What `am doctor health` needs to tell a converging active-reservation
/// reconciler from a stuck or absent one: when the last pass completed and
/// when one last republished a missing active artifact (br-kp1in.19).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveReservationProgress {
    pub pid: u32,
    /// Completion of the last pass, microseconds since the epoch.
    pub pass_us: i64,
    /// The last pass, by any owner of this mailbox, that republished at least
    /// one missing active artifact.
    pub last_repair_us: Option<i64>,
}

#[must_use]
pub fn progress_path(storage_root: &Path) -> PathBuf {
    storage_root.join("doctor").join(PROGRESS_FILE)
}

/// Replace the progress record atomically. When several processes own
/// reconcilers for one mailbox, the latest repair any of them recorded is
/// kept, so one idle owner cannot hide another's progress. A `doctor` path
/// that is not a plain directory is refused, never followed.
pub fn record_progress(
    storage_root: &Path,
    progress: &ActiveReservationProgress,
) -> std::io::Result<()> {
    super::record_reconcile_progress(storage_root, PROGRESS_FILE, || {
        let mut merged = progress.clone();
        if let Some(previous) = read_progress(storage_root) {
            let previous_repair = previous
                .last_repair_us
                .filter(|ts_us| *ts_us <= progress.pass_us.saturating_add(PROGRESS_CLOCK_SKEW_US));
            merged.last_repair_us = merged.last_repair_us.max(previous_repair);
        }
        serde_json::to_vec(&merged).map_err(std::io::Error::other)
    })
}

/// The last recorded progress; `None` when absent, oversized, or unreadable.
#[must_use]
pub fn read_progress(storage_root: &Path) -> Option<ActiveReservationProgress> {
    let bytes = mcp_agent_mail_core::disk::read_regular_file_no_follow_bounded(
        &progress_path(storage_root),
        MAX_PROGRESS_BYTES,
    )
    .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Read-only candidate view used by `reservation_parity` to check whether a
/// missing active artifact row satisfies the exact source and destination
/// invariants required by [`reconcile_active_reservations`] (br-kp1in.19).
#[derive(Debug, Clone, Copy)]
pub struct ActiveReservationCandidate<'a> {
    pub id: i64,
    pub project_id: i64,
    pub agent_id: i64,
    pub slug: &'a str,
    pub human_key: &'a str,
    pub resolved_agent_name: Option<&'a str>,
    pub path_pattern: &'a str,
    pub reason: &'a str,
    pub exclusive: i64,
    pub revision: i64,
    pub created_ts: i64,
    pub expires_ts: i64,
    pub hot_release_ts: Option<i64>,
    pub ledger_release_ts: Option<i64>,
    pub live_generation: Option<&'a str>,
}

/// Whether [`reconcile_active_reservations`] can reconstruct the missing
/// generation-stamped artifact for `candidate` once its 30s grace window
/// elapses. Rows with missing generation authority, missing holder agents,
/// invalid archive components/patterns, expired leases, or an occupied/symlinked
/// destination are permanently deferred by the reconciler and must not be
/// counted as converging.
#[must_use]
pub fn is_reconcilable_missing_active_reservation(
    candidate: &ActiveReservationCandidate<'_>,
    storage_root: &Path,
    now_us: i64,
) -> bool {
    let Some(generation) = candidate.live_generation else {
        return false;
    };
    if generation.is_empty()
        || generation.len() > 128
        || !generation.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return false;
    }
    let Some(agent_name) = candidate.resolved_agent_name else {
        return false;
    };
    if candidate.hot_release_ts.is_some_and(|ts| ts > 0) || candidate.ledger_release_ts.is_some() {
        return false;
    }
    if candidate.id <= 0 || candidate.project_id <= 0 || candidate.agent_id <= 0 {
        return false;
    }
    if crate::validate_archive_component("project slug", candidate.slug).is_err()
        || crate::validate_archive_component("agent name", agent_name).is_err()
    {
        return false;
    }
    let pattern = candidate.path_pattern.trim();
    let compiled = mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(pattern);
    if !Path::new(candidate.human_key).is_absolute()
        || pattern.is_empty()
        || candidate.path_pattern.contains("..")
        || Path::new(pattern).is_absolute()
        || !compiled.is_matchable()
        || !matches!(candidate.exclusive, 0 | 1)
        || candidate.revision < 0
        || candidate.created_ts <= 0
        || candidate.expires_ts <= candidate.created_ts
        || candidate.expires_ts <= now_us
        || [candidate.created_ts, candidate.expires_ts]
            .into_iter()
            .any(|ts| chrono::DateTime::from_timestamp_micros(ts).is_none())
    {
        return false;
    }
    let source_bytes = candidate
        .path_pattern
        .len()
        .saturating_add(candidate.reason.len())
        .saturating_add(candidate.slug.len())
        .saturating_add(candidate.human_key.len())
        .saturating_add(agent_name.len())
        .saturating_add(generation.len())
        .saturating_add(64);
    if i64::try_from(source_bytes).is_err_and(|_| true)
        || i64::try_from(source_bytes).unwrap_or(i64::MAX) > SOURCE_BYTES
    {
        return false;
    }
    let target = storage_root
        .join("projects")
        .join(candidate.slug)
        .join("file_reservations")
        .join(reservation_artifact_filename(
            Some(generation),
            candidate.id,
        ));
    !crate::path_existing_prefix_has_symlink(&target).unwrap_or(true)
        && fs::symlink_metadata(&target).is_err()
}

/// Finite ID rounds keep older missing artifacts reachable under new grants.
/// Retry IDs belong to the same source identity and share the original pass
/// budgets. Rebinding a replacement source discards both discovery and retry
/// hints; no stored hint grants authority to publish an artifact.
#[derive(Debug, Default)]
pub struct ActiveReservationCursor {
    identity: String,
    after: i64,
    ceiling: Option<i64>,
    retries: RetryQueue,
    retry_first: bool,
}

/// A bounded pass, not a certificate that every active lease is archived.
#[derive(Debug, Default, Serialize)]
pub struct ActiveReservationReport {
    pub scanned: usize,
    pub unchanged: usize,
    pub attempted: usize,
    pub repaired: usize,
    pub deferred: usize,
    pub deferred_transient: usize,
    pub retry_len: usize,
    /// The finite metadata scan advanced, even when no eligible lease needed
    /// a payload read. This is not a repair or permission to skip a candidate.
    pub discovery_advanced: bool,
    /// Discovery has more candidates, or retained retry debt still exists.
    /// Cooling retries remain debt even when this pass scans no payloads.
    pub more: bool,
    pub interrupted: bool,
}

#[derive(Debug)]
struct RepairFailure {
    detail: String,
    transient: bool,
}

impl RepairFailure {
    fn source_unavailable(error: impl std::fmt::Display) -> Self {
        Self {
            detail: source_error(error),
            transient: true,
        }
    }
}

impl From<String> for RepairFailure {
    fn from(detail: String) -> Self {
        Self {
            detail,
            transient: false,
        }
    }
}

impl From<&str> for RepairFailure {
    fn from(detail: &str) -> Self {
        detail.to_string().into()
    }
}

impl From<crate::StorageError> for RepairFailure {
    fn from(error: crate::StorageError) -> Self {
        let transient = matches!(
            &error,
            crate::StorageError::LockContention { .. }
                | crate::StorageError::LockTimeout(_)
                | crate::StorageError::GitIndexLock { .. }
        ) || matches!(&error, crate::StorageError::Git(error)
            if error.code() == git2::ErrorCode::Locked)
            || matches!(&error, crate::StorageError::Io(error)
                if matches!(error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::AlreadyExists
                        | std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::ResourceBusy
                        | std::io::ErrorKind::StorageFull
                        | std::io::ErrorKind::QuotaExceeded
                        | std::io::ErrorKind::OutOfMemory)
                    || crate::recovery::is_file_descriptor_exhaustion(error));
        // AlreadyExists can be a concurrent create-only publisher. A retry
        // revalidates its file; it never changes noclobber into replacement.
        // Resource pressure likewise proves no conflicting lease. Every
        // retained ID must reread its current grant/release state on retry.
        Self {
            detail: error.to_string(),
            transient,
        }
    }
}

#[derive(Debug, PartialEq)]
struct Source {
    id: i64,
    project_id: i64,
    agent_id: i64,
    slug: String,
    generation: String,
    artifact: Value,
    // A foreground grant bypasses maintenance's grace and gets one bounded
    // turn at publication. All lifecycle and identity checks still apply.
    embedded_grant: bool,
}

fn invalid(message: impl Into<String>) -> crate::StorageError {
    crate::StorageError::InvalidPath(message.into())
}

fn source_error(error: impl std::fmt::Display) -> String {
    let error = DbError::Sqlite(error.to_string());
    corruption_circuit_breaker().observe_error(&error);
    format!("active reservation source unavailable: {error}")
}

fn outcome<T, E: std::fmt::Display>(value: Outcome<T, E>) -> Result<T, String> {
    match value {
        Outcome::Ok(value) => Ok(value),
        Outcome::Err(error) => Err(source_error(error)),
        Outcome::Cancelled(_) => Err("active reservation repair cancelled".into()),
        Outcome::Panicked(_) => Err("active reservation source panicked".into()),
    }
}

fn timestamp(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value.as_str().and_then(|text| {
            text.trim()
                .parse()
                .ok()
                .or_else(|| mcp_agent_mail_core::iso_to_micros(text.trim()))
        })
    })
}

fn validate_source(cx: &Cx, pool: &DbPool, config: &Config) -> Result<(), String> {
    let selected =
        mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(&config.database_url)
            .ok_or("active reservation repair requires a file-backed mailbox")?;
    if fs::canonicalize(selected).map_err(source_error)?
        != fs::canonicalize(pool.sqlite_path()).map_err(source_error)?
        || pool.search_identity_path() != pool.sqlite_path()
        || fs::canonicalize(pool.storage_root()).map_err(source_error)?
            != fs::canonicalize(&config.storage_root).map_err(source_error)?
    {
        return Err("active reservation repair refuses a foreign source or archive root".into());
    }
    let conn = outcome(block_on(pool.acquire(cx)))?;
    let rows = conn
        .query_sync("PRAGMA query_only", &[])
        .map_err(source_error)?;
    if rows.first().and_then(|row| row.get_as::<i64>(0).ok()) != Some(0) {
        return Err("query-only snapshots cannot authorize active reservation repair".into());
    }
    Ok(())
}

fn read_source(cx: &Cx, pool: &DbPool, id: i64) -> Result<Option<Source>, RepairFailure> {
    read_source_with_recent(cx, pool, id, false)
}

fn read_source_with_recent(
    cx: &Cx,
    pool: &DbPool,
    id: i64,
    admit_recent: bool,
) -> Result<Option<Source>, RepairFailure> {
    let conn = outcome(block_on(pool.acquire(cx))).map_err(|detail| RepairFailure {
        detail,
        transient: true,
    })?;
    let result =
        read_source_connection_with_recent(&conn, id, admit_recent, || pool.mailbox_now_micros());
    if result.as_ref().is_err_and(|error| error.transient) {
        // Retrying the same failed pager in the worker's single idle slot can
        // wedge otherwise valid grants indefinitely. Successful reads that
        // expose conflicting lease evidence must not churn the pool instead.
        mcp_agent_mail_db::close_db_conn(conn.detach(), "failed active reservation source read");
    }
    result
}

#[cfg(test)]
fn read_source_connection(conn: &DbConn, id: i64) -> Result<Option<Source>, RepairFailure> {
    read_source_connection_with_recent(conn, id, false, || Ok(mcp_agent_mail_db::now_micros()))
}

fn read_source_connection_with_recent(
    conn: &DbConn,
    id: i64,
    admit_recent: bool,
    sample: impl FnOnce() -> mcp_agent_mail_db::DbResult<i64>,
) -> Result<Option<Source>, RepairFailure> {
    // One SQL snapshot supplies the holder, generation and both release stores.
    // The size predicate bounds materialized strings, not the SQL engine's work.
    let rows = super::query_reservation_source(conn, id, SOURCE_BYTES)
        .map_err(RepairFailure::source_unavailable)?;
    let [row] = rows.as_slice() else {
        return Err(
            "active reservation source missing, oversized, or without holder authority".into(),
        );
    };
    let integer = |key| row.get_named::<i64>(key).map_err(source_error);
    let text = |key| row.get_named::<String>(key).map_err(source_error);
    let hot = row
        .get_named::<Option<String>>("hot_release")
        .map_err(source_error)?;
    let ledger = row
        .get_named::<Option<i64>>("ledger_release")
        .map_err(source_error)?;
    // A malformed release is uncertainty, never proof that this lease is active.
    if let Some(hot) = hot {
        let hot =
            timestamp(&Value::String(hot)).ok_or("malformed reservation release timestamp")?;
        if hot > 0 {
            return Ok(None);
        }
    }
    if let Some(ledger) = ledger {
        if ledger > 0 {
            return Ok(None);
        }
        return Err("malformed reservation release ledger timestamp".into());
    }
    let created = integer("created_ts")?;
    let expires = integer("expires_ts")?;
    let now = sample().map_err(source_error)?;
    if expires <= now || (!admit_recent && created > now.saturating_sub(GRANT_GRACE_US)) {
        return Ok(None);
    }
    let generation = row
        .get_named::<Option<String>>("generation_id")
        .map_err(source_error)?
        .ok_or("active reservation repair requires a database generation")?;
    if generation.is_empty()
        || generation.len() > 128
        || !generation.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("active reservation database generation is invalid".into());
    }
    let slug = text("slug")?;
    let name = text("name")?;
    crate::validate_archive_component("project slug", &slug).map_err(source_error)?;
    crate::validate_archive_component("agent name", &name).map_err(source_error)?;
    let key = text("human_key")?;
    let pattern = text("path_pattern")?;
    let compiled = mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(pattern.trim());
    let exclusive = integer("exclusive")?;
    let revision = integer("revision")?;
    if id <= 0
        || integer("id")? != id
        || integer("project_id")? <= 0
        || integer("agent_id")? <= 0
        || !Path::new(&key).is_absolute()
        || pattern.trim().is_empty()
        || pattern.contains("..")
        || Path::new(pattern.trim()).is_absolute()
        || !compiled.is_matchable()
        || !matches!(exclusive, 0 | 1)
        || revision < 0
        || created <= 0
        || expires <= created
        || [created, expires]
            .into_iter()
            .any(|ts| chrono::DateTime::from_timestamp_micros(ts).is_none())
    {
        return Err("active reservation identity or timestamps are invalid".into());
    }
    Ok(Some(Source {
        id,
        project_id: integer("project_id")?,
        agent_id: integer("agent_id")?,
        slug,
        generation: generation.clone(),
        embedded_grant: admit_recent,
        artifact: json!({
            "id": id, "project": key, "agent": name, "path_pattern": pattern.trim(),
            "exclusive": exclusive != 0, "reason": text("reason")?, "revision": revision,
            "created_ts": mcp_agent_mail_db::micros_to_iso(created),
            "expires_ts": mcp_agent_mail_db::micros_to_iso(expires),
            "db_generation": generation,
        }),
    }))
}

fn validate_evidence(source: &Source, value: &Value) -> crate::Result<()> {
    // Share ordinary writers' lifecycle checks, including the guard's
    // agent_name/path aliases. The stricter checks below also require every
    // canonical identity field before recovery can replace existing evidence.
    crate::validate_reservation_publication_version(source.id, &source.artifact, value)?;
    for field in ["id", "project", "agent", "path_pattern", "db_generation"] {
        if value.get(field) != source.artifact.get(field) {
            return Err(invalid(format!(
                "active reservation {field} conflicts; evidence preserved"
            )));
        }
    }
    let newer_revision = crate::reservation_publication_revision(source.id, &source.artifact)?
        > crate::reservation_publication_revision(source.id, value)?;
    if value["exclusive"].as_bool().is_none()
        || (!newer_revision && value["exclusive"] != source.artifact["exclusive"])
        || (!newer_revision && value["reason"] != source.artifact["reason"])
    {
        return Err(invalid(
            "active reservation intent conflicts without a newer revision; evidence preserved",
        ));
    }
    if timestamp(&value["created_ts"]) != timestamp(&source.artifact["created_ts"]) {
        return Err(invalid(
            "active reservation creation identity conflicts; preserved",
        ));
    }
    if !value["released_ts"].is_null() && timestamp(&value["released_ts"]).is_none_or(|ts| ts > 0) {
        return Err(invalid(
            "terminal or malformed archive release cannot become active",
        ));
    }
    if timestamp(&value["expires_ts"])
        .is_none_or(|ts| Some(ts) > timestamp(&source.artifact["expires_ts"]))
    {
        return Err(invalid(
            "archive expiry is missing or newer than the live source; preserved",
        ));
    }
    Ok(())
}

/// Whether an archived lease records the source's expiry and intent revision.
fn is_current(source: &Source, value: &Value) -> crate::Result<bool> {
    Ok(
        timestamp(&value["expires_ts"]) == timestamp(&source.artifact["expires_ts"])
            && crate::reservation_publication_revision(source.id, value)?
                == crate::reservation_publication_revision(source.id, &source.artifact)?,
    )
}

/// A first look at the leases of one pass, nearly all of which are in order.
///
/// It takes neither the publication fence nor the project lock, so it never
/// makes a writer wait or waits for one. The only thing it can establish is that
/// the file and HEAD both hold a lease as the source has just described it. Any
/// doubt, an unreadable file included, leaves the lease to [`repair_one`].
#[derive(Default)]
struct Observation {
    directories: CommittedDirectories,
    /// Opened once per pass. A pass reads the blob of each lease at most once,
    /// so objects libgit2 keeps cannot hide one that was lost in the meantime.
    repository: Option<(PathBuf, Repository)>,
}

impl Observation {
    fn holds(
        &mut self,
        config: &Config,
        source: &Source,
        archive_state: &mut ReservationArchiveState,
    ) -> bool {
        let held = self.compare(config, source).ok().flatten();
        if let Some(value) = &held {
            archive_state.working = reservation_artifact_state(Some(value));
            archive_state.committed = reservation_artifact_state(Some(value));
        }
        held.is_some()
    }

    /// The lease both copies agree on, if it is the one the source describes.
    fn compare(&mut self, config: &Config, source: &Source) -> crate::Result<Option<Value>> {
        let Some(archive) = crate::open_archive(config, &source.slug)? else {
            return Ok(None);
        };
        let root = crate::archive_project_root_checked(&archive)?;
        let repo_root = crate::archive_repo_root_checked(&archive)?;
        if self
            .repository
            .as_ref()
            .is_none_or(|(opened, _)| opened != repo_root)
        {
            self.repository = Some((repo_root.to_path_buf(), Repository::open(repo_root)?));
        }
        let Some((_, repo)) = &self.repository else {
            return Ok(None);
        };
        let tree = head_tree(repo)?;
        let copies = |path: &Path| -> crate::Result<_> {
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, path)?;
            Ok([
                read_artifact(path)?,
                committed_artifact_in(&self.directories, repo, tree.as_ref(), &relative)?,
            ])
        };
        let foreign_project = copies(&root.join("project.json"))?
            .iter()
            .flatten()
            .any(|project| {
                project.value["slug"] != source.slug
                    || project.value["human_key"] != source.artifact["project"]
            });
        if foreign_project {
            return Ok(None);
        }
        let path = root
            .join("file_reservations")
            .join(reservation_artifact_filename(
                Some(&source.generation),
                source.id,
            ));
        let [Some(working), Some(committed)] = copies(&path)? else {
            return Ok(None);
        };
        if working.bytes != committed.bytes || !is_current(source, &working.value)? {
            return Ok(None);
        }
        validate_evidence(source, &working.value)?;
        Ok(Some(working.value))
    }
}

/// Publish complete bytes only to an absent destination. A competing writer, including
/// one that publishes a release after our last DB read, always keeps its file.
fn publish_missing(path: &Path, bytes: &[u8]) -> crate::Result<()> {
    crate::ensure_parent_dir(path)?;
    if crate::path_existing_prefix_has_symlink(path)? {
        return Err(invalid("active reservation destination contains a symlink"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid("reservation has no parent directory"))?;
    let mut staged = tempfile::Builder::new()
        .prefix(".active-reservation-")
        .tempfile_in(parent)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    let file = staged
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    file.sync_all()?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn repair_one(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    original: &Source,
    attempted: &mut bool,
    stop: &AtomicBool,
    archive_state: &mut ReservationArchiveState,
    directories: &CommittedDirectories,
) -> Result<bool, RepairFailure> {
    checkpoint(cx, stop)?;
    // An exhausted pool may be owned by a borrower that needs this archive
    // fence before returning its connection. Checkout must precede BOTH
    // archive locks; all source rechecks below reuse this same connection.
    let checkout = pool.acquire(cx);
    #[cfg(test)]
    let checkout = tests::observe_checkout_pending(checkout);
    let conn = outcome(block_on(checkout)).map_err(|detail| RepairFailure {
        detail,
        transient: true,
    })?;
    let mut conn = Some(conn);
    // Keep the source lease out of an unbounded archive wait. Use the same
    // native fence and project locks as terminal/message recovery, not a
    // second publication protocol or a detached writer.
    let cancelled = || stop.load(Ordering::Acquire) || cx.checkpoint().is_err();
    let mutation = if original.embedded_grant {
        crate::ArchiveMutationGuard::begin_repair(&config.storage_root, cancelled)
    } else {
        crate::ArchiveMutationGuard::try_begin_repair(&config.storage_root, cancelled)
    }
    .map_err(RepairFailure::from)?;
    let archive = crate::ensure_archive(config, &original.slug).map_err(RepairFailure::from)?;
    // The project-lock closure returns StorageError. Retain the classification
    // of an unavailable source recheck instead of disguising it as conflicting
    // archive evidence when crossing that boundary.
    let mut source_transient = false;
    let publish = || {
        checkpoint(cx, stop)?;
        if read_source_connection_with_recent(
            conn.as_ref().expect("retained source connection"),
            original.id,
            original.embedded_grant,
            || pool.mailbox_now_micros(),
        )
        .map_err(|error| {
            source_transient |= error.transient;
            invalid(error.detail)
        })?
        .as_ref()
            != Some(original)
        {
            return Err(invalid(
                "active reservation source changed before publication",
            ));
        }
        let root = crate::archive_project_root_checked(&archive)?;
        let repo_root = crate::archive_repo_root_checked(&archive)?;
        let repo = Repository::open(repo_root)?;
        let tree = head_tree(&repo)?;
        let project_path = root.join("project.json");
        let project_rel = crate::rel_path_cached(&archive.canonical_repo_root, &project_path)?;
        for artifact in [
            read_artifact(&project_path)?,
            committed_artifact_in(directories, &repo, tree.as_ref(), &project_rel)?,
        ]
        .into_iter()
        .flatten()
        {
            if artifact.value["slug"] != original.slug
                || artifact.value["human_key"] != original.artifact["project"]
            {
                return Err(invalid(
                    "archived project conflicts with active reservation source",
                ));
            }
        }
        let path = root
            .join("file_reservations")
            .join(reservation_artifact_filename(
                Some(&original.generation),
                original.id,
            ));
        let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path)?;
        let working = read_artifact(&path)?;
        archive_state.working = reservation_artifact_state(working.as_ref().map(|a| &a.value));
        let committed = committed_artifact_in(directories, &repo, tree.as_ref(), &relative)?;
        archive_state.committed = reservation_artifact_state(committed.as_ref().map(|a| &a.value));
        for artifact in [working.as_ref(), committed.as_ref()].into_iter().flatten() {
            validate_evidence(original, &artifact.value)?;
        }
        let bytes = if let Some(working) = &working {
            // A newer durable revision orders intent changes even when the
            // expiry stayed fixed. Preserve unknown surviving fields while
            // restoring every authoritative field from the same DB snapshot.
            if is_current(original, &working.value)? {
                working.bytes.clone()
            } else {
                // validate_evidence checked both working and committed
                // snapshots against the same source revision before staging.
                let mut renewed = working.value.clone();
                renewed
                    .as_object_mut()
                    .expect("validated artifact object")
                    .extend(
                        original
                            .artifact
                            .as_object()
                            .expect("source object")
                            .clone(),
                    );
                serde_json::to_vec_pretty(&renewed)?
            }
        } else {
            let mut value = committed
                .as_ref()
                .map_or_else(|| json!({}), |a| a.value.clone());
            let object = value.as_object_mut().expect("validated artifact object");
            // Source absence is authoritative. Do not retain a historical
            // nonpositive release spelling that another reader could misread.
            object.remove("released_ts");
            object.extend(
                original
                    .artifact
                    .as_object()
                    .expect("source object")
                    .clone(),
            );
            serde_json::to_vec_pretty(&value)?
        };
        if bytes.len() > ARTIFACT_BYTES {
            return Err(invalid("active reservation artifact exceeds byte bound"));
        }
        if working.as_ref().is_some_and(|a| a.bytes == bytes)
            && committed.as_ref().is_some_and(|a| a.bytes == bytes)
        {
            return Ok(false);
        }
        let staged_renewal = if working.as_ref().is_some_and(|a| a.bytes != bytes) {
            // All ordinary grant/renew/release writers converge on
            // publish_reservation_writes, which takes this same fence, process
            // mutex and .archive.lock before its renames. Stage within that
            // ownership, then recheck the live source and exact destination
            // after the potentially slow fsync. A cancelled or superseded
            // candidate drops its private stage without publishing it.
            checkpoint(cx, stop)?;
            *attempted = true;
            let staged = crate::StagedArchiveWrites::stage(vec![(path.clone(), bytes.clone())])?;
            #[cfg(test)]
            tests::after_renewal_stage(conn.as_ref().expect("retained source connection"), &path);
            Some(staged)
        } else {
            None
        };
        checkpoint(cx, stop)?;
        if read_source_connection_with_recent(
            conn.as_ref().expect("retained source connection"),
            original.id,
            original.embedded_grant,
            || pool.mailbox_now_micros(),
        )
        .map_err(|error| {
            source_transient |= error.transient;
            invalid(error.detail)
        })?
        .as_ref()
            != Some(original)
        {
            return Err(invalid(
                "active reservation source changed during verification",
            ));
        }
        // Publication needs the outer generation lease, not a pool slot.
        // Release capacity before filesystem syncs and Git commit work.
        drop(conn.take());
        if read_artifact(&path)?.as_ref().map(|a| &a.bytes) != working.as_ref().map(|a| &a.bytes) {
            return Err(invalid(
                "active reservation artifact changed during verification; preserved",
            ));
        }
        checkpoint(cx, stop)?;
        *attempted = true;
        if let Some(staged) = staged_renewal {
            staged.publish()?;
            #[cfg(unix)]
            fs::File::open(path.parent().expect("reservation parent"))?.sync_all()?;
        } else if working.is_none() {
            publish_missing(&path, &bytes)?;
        }
        // The commit helper reads the current file under the same project
        // ownership. No captured ACTIVE WriteOp is queued for later overwrite.
        checkpoint(cx, stop)?;
        crate::commit_paths_with_retry(
            repo_root,
            config,
            &format!("repair: active reservation {} coverage", original.id),
            &[relative.as_str()],
        )?;
        let verified = Repository::open(repo_root)?;
        let tree = head_tree(&verified)?
            .ok_or_else(|| invalid("active reservation commit has no HEAD"))?;
        let entry = tree.get_path(Path::new(&relative))?;
        if entry.kind() != Some(ObjectType::Blob)
            || !matches!(entry.filemode(), 0o100644 | 0o100755)
            || entry.id()
                != Oid::hash_object_ext(ObjectType::Blob, &bytes, entry.id().object_format())?
            || verified.find_blob(entry.id())?.content() != bytes
            || read_artifact(&path)?.is_none_or(|a| a.bytes != bytes)
        {
            return Err(invalid(
                "active reservation changed during commit; current evidence retained",
            ));
        }
        Ok(true)
    };
    let result = archive.with_reservation_repair_lock(
        || stop.load(Ordering::Acquire) || cx.checkpoint().is_err(),
        publish,
    );
    drop(mutation);
    if source_transient && let Some(conn) = conn.take() {
        mcp_agent_mail_db::close_db_conn(
            conn.detach(),
            "failed active reservation publication source read",
        );
    }
    result.map_err(|error| {
        let mut failure = RepairFailure::from(error);
        failure.transient |= source_transient;
        failure
    })
}

fn checkpoint(cx: &Cx, stop: &AtomicBool) -> crate::Result<()> {
    if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "active reservation repair cancelled",
        )
        .into());
    }
    Ok(())
}

/// Verify/publish a just-committed embedded grant from current live authority.
/// The saved result proves only immutable identity, never current lease state.
/// Unlike a maintenance scan, an explicit grant need not wait thirty seconds.
/// Every guarded source recheck uses that same eligibility policy.
///
/// `None` means the live source proves the lease released or expired. `Some`
/// means current active coverage was verified in both the working tree and Git;
/// its boolean reports whether repair was needed. A stale, conflicting or
/// unavailable source is an error and cannot be presented as a durable grant.
pub(crate) fn reconcile_mailbox_reservation(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    reservation: &FileReservationRow,
    expected_generation: &str,
) -> Result<Option<bool>, String> {
    let stop = AtomicBool::new(false);
    checkpoint(cx, &stop).map_err(|error| error.to_string())?;
    let id = reservation
        .id
        .filter(|id| *id > 0)
        .ok_or("embedded reservation publication requires a positive identity")?;
    if expected_generation.is_empty()
        || expected_generation.len() > 128
        || !expected_generation
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("embedded reservation publication requires a captured live generation".into());
    }
    if mcp_agent_mail_core::global_metrics()
        .system
        .disk_pressure_level
        .load()
        >= mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64()
    {
        return Err("critical disk pressure prevented reservation artifact publication".into());
    }
    if corruption_circuit_breaker().is_tripped() {
        return Err("embedded reservation publication refused: corruption breaker open".into());
    }
    let _activity = mcp_agent_mail_db::write_barrier::try_begin_write_activity()
        .ok_or("embedded reservation publication deferred by recovery promotion")?;
    validate_source(cx, pool, config)?;
    let Some(source) = read_source_with_recent(cx, pool, id, true).map_err(|error| error.detail)?
    else {
        return Ok(None);
    };
    let revision = crate::reservation_publication_revision(id, &source.artifact)
        .map_err(|error| error.to_string())?;
    if source.generation != expected_generation
        || source.project_id != reservation.project_id
        || source.agent_id != reservation.agent_id
        || timestamp(&source.artifact["created_ts"]) != Some(reservation.created_ts)
        || source.artifact["path_pattern"].as_str() != Some(reservation.path_pattern.trim())
        || reservation.revision < 0
        || revision < reservation.revision
        || (source.artifact["exclusive"].as_bool().map(i64::from) != Some(reservation.exclusive)
            && revision <= reservation.revision)
    {
        return Err(
            "embedded reservation identity or generation changed; archive preserved".into(),
        );
    }
    repair_one(
        cx,
        pool,
        config,
        &source,
        &mut false,
        &stop,
        &mut ReservationArchiveState::default(),
        &CommittedDirectories::default(),
    )
    .map(Some)
    .map_err(|error| error.detail)
}

struct ActiveSelection {
    ids: Vec<i64>,
    started_after: i64,
    ineligible_prefix: i64,
    examined_through: i64,
    more: bool,
}

// The caller owns database admission throughout source binding and selection.
// Bound the primary-key page before applying eligibility: a LIMIT on matching
// leases alone can scan an entire released history while holding admission.
fn select_ids(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    cursor: &mut ActiveReservationCursor,
) -> Result<ActiveSelection, String> {
    validate_source(cx, pool, config)?;
    let identity = pool.sqlite_identity_key();
    if cursor.identity != identity {
        *cursor = ActiveReservationCursor {
            identity,
            ..Default::default()
        };
    }
    let conn = outcome(block_on(pool.acquire(cx)))?;
    let (after, ceiling) = if let Some(ceiling) = cursor.ceiling {
        (cursor.after, ceiling)
    } else {
        let rows = conn
            .query_sync("SELECT COALESCE(MAX(id), 0) FROM file_reservations", &[])
            .map_err(source_error)?;
        (
            0,
            rows.first()
                .ok_or("reservation ID aggregate missing")?
                .get_as::<i64>(0)
                .map_err(source_error)?,
        )
    };
    let now = pool.mailbox_now_micros().map_err(source_error)?;
    let rows = conn.query_sync(
        "SELECT id, CASE WHEN expires_ts > ?3 AND created_ts <= ?4 \
         AND (released_ts IS NULL OR released_ts <= 0) \
         AND NOT EXISTS (SELECT 1 FROM file_reservation_releases rr WHERE rr.reservation_id = file_reservations.id) \
         THEN 1 ELSE 0 END AS eligible \
         FROM file_reservations WHERE id > ?1 AND id <= ?2 ORDER BY id LIMIT ?5",
        &[after.into(), ceiling.into(), now.into(),
          now.saturating_sub(GRANT_GRACE_US).into(),
          i64::try_from(DISCOVERY_ROWS_PER_PASS).expect("small discovery bound").into()],
    ).map_err(source_error)?;
    let mut ids = Vec::new();
    let mut last = after;
    let mut ineligible_prefix = after;
    let mut examined_through = after;
    let mut truncated = false;
    for row in &rows {
        let id = row.get_named::<i64>("id").map_err(source_error)?;
        let eligible = row.get_named::<i64>("eligible").map_err(source_error)?;
        if id <= last || id > ceiling || !matches!(eligible, 0 | 1) {
            return Err("active reservation page contains invalid selection evidence".into());
        }
        last = id;
        if truncated {
            continue;
        }
        if eligible == 1 {
            if ids.len() == usize::try_from(IDS_PER_PASS).expect("small ID bound") {
                truncated = true;
                continue;
            }
            ids.push(id);
        } else if ids.is_empty() {
            ineligible_prefix = id;
        }
        examined_through = id;
    }
    // Publish a new round only after the complete metadata page decoded. Its
    // eligible IDs remain unconsumed until the ordinary source/publication loop.
    cursor.after = after;
    cursor.ceiling = Some(ceiling);
    Ok(ActiveSelection {
        ids,
        started_after: after,
        ineligible_prefix,
        examined_through,
        more: truncated || (rows.len() == DISCOVERY_ROWS_PER_PASS && last < ceiling),
    })
}

/// Repair missing artifacts and lost mutations for settled active leases.
/// The pass never modifies database rows. Existing generation-stamped artifacts
/// may advance their expiry or durable revision while preserving lease identity;
/// terminal, newer, malformed or conflicting evidence remains untouched.
/// Thirty-second-old grants are eligible; expired, released, unversioned and
/// ambiguous sources remain untouched. Row selection and writes are bounded,
/// but this is not a hard deadline on SQLite, Git or filesystem operations.
///
/// Closed database admission defers before consuming a candidate. A busy global
/// archive fence or project lock retains that lease in a bounded retry lane so
/// it need not wait behind the rest of a discovery round. Retry and discovery
/// share the original 32-source/four-write limits and alternate across passes;
/// repeated contention backs off. Conflicts never enter the retry queue. Worker
/// shutdown reaches lock admission and publication checkpoints; completed files
/// remain evidence for a safe retry. All hints remain process-local.
pub fn reconcile_active_reservations(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    cursor: &mut ActiveReservationCursor,
    stop: &AtomicBool,
) -> Result<ActiveReservationReport, String> {
    let mut report = ActiveReservationReport::default();
    if checkpoint(cx, stop).is_err() {
        report.interrupted = true;
        return Ok(report);
    }
    if corruption_circuit_breaker().is_tripped() {
        return Err("active reservation repair refused: corruption breaker open".into());
    }
    let selected = {
        let _selection = mcp_agent_mail_db::write_barrier::try_begin_write_activity().ok_or(
            "active reservation repair deferred: recovery promotion or admission contention",
        )?;
        select_ids(cx, pool, config, cursor)?
    };
    if checkpoint(cx, stop).is_err() {
        report.interrupted = true;
        report.retry_len = cursor.retries.len();
        report.more = true;
        return Ok(report);
    }
    let selected_identity = cursor.identity.clone();
    let mut scan_more = selected.more;
    let last_selected = selected.ids.last().copied();
    cursor.after = selected.ineligible_prefix;
    let mut scan = selected.ids.into_iter().peekable();
    let mut retries = cursor.retries.due(Instant::now()).into_iter();
    let mut seen = HashSet::new();
    let mut observation = Observation::default();
    loop {
        // At capacity only retained IDs can free space. Otherwise alternate
        // lanes so sustained contention cannot starve unrelated discoveries.
        let next = if cursor.retry_first || cursor.retries.is_full() {
            retries
                .next()
                .map(|id| (id, true))
                .or_else(|| scan.next().map(|id| (id, false)))
        } else {
            scan.next()
                .map(|id| (id, false))
                .or_else(|| retries.next().map(|id| (id, true)))
        };
        let Some((id, is_retry)) = next else {
            break;
        };
        if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
            report.interrupted = true;
            scan_more = true;
            break;
        }
        // A scan duplicate may advance its position but cannot bypass a
        // retained ID's cooldown or consume the retry lane's payload budget.
        if !is_retry && (cursor.retries.contains(id) || seen.contains(&id)) {
            cursor.after = id;
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        if report.attempted >= WRITES_PER_PASS
            || report.scanned >= usize::try_from(IDS_PER_PASS).expect("small ID bound")
        {
            scan_more |= !is_retry || scan.peek().is_some();
            break;
        }
        if cursor.retries.is_full() && !cursor.retries.contains(id) {
            // Never advance past an ID whose transient failure could not be
            // retained. Existing retries keep their FIFO positions and bounds.
            scan_more = true;
            break;
        }
        if corruption_circuit_breaker().is_tripped() {
            return Err("active reservation repair stopped: source corruption observed".into());
        }
        // A promotion may have run after selection. Never apply a retained ID
        // page to an observed replacement source, and never wait while closed.
        let activity = mcp_agent_mail_db::write_barrier::try_begin_write_activity().ok_or(
            "active reservation repair deferred: recovery promotion or admission contention",
        )?;
        if pool.sqlite_identity_key() != selected_identity {
            return Err(
                "active reservation source changed after selection; rescan required".into(),
            );
        }
        let mut attempted = false;
        let mut archive_state = ReservationArchiveState::default();
        let (source, result) = match read_source(cx, pool, id) {
            Ok(Some(source)) => {
                let result = if observation.holds(config, &source, &mut archive_state) {
                    Ok(false)
                } else {
                    repair_one(
                        cx,
                        pool,
                        config,
                        &source,
                        &mut attempted,
                        stop,
                        &mut archive_state,
                        &observation.directories,
                    )
                };
                (Some(source), result)
            }
            Ok(None) => (None, Ok(false)),
            Err(error) => (None, Err(error)),
        };
        // Do not retain source/promotion authority across outer diagnostics.
        drop(activity);
        if let Some(source) = source {
            tracing::info!(target: "maintenance", event = "active_reservation_reconcile",
                reservation_id = source.id, project = %source.slug,
                generation = %source.generation, db_state = "active",
                archive_state = ?archive_state,
                action = "verify_active_reservation", outcome = ?result,
                "active reservation archive reconciliation decision");
        } else {
            super::log_reservation_source_decision(
                id,
                if result.is_err() {
                    "unavailable"
                } else {
                    "not_active"
                },
                "verify_active_reservation",
                &result,
            );
        }
        report.attempted += usize::from(attempted);
        if checkpoint(cx, stop).is_err() {
            report.interrupted = true;
            scan_more = true;
            break;
        }
        report.scanned += 1;
        cursor.retry_first = !is_retry;
        match result {
            Ok(repaired) => {
                if repaired {
                    report.repaired += 1;
                } else {
                    report.unchanged += 1;
                }
                cursor.retries.forget(id);
            }
            Err(failure) => {
                report.deferred += 1;
                tracing::warn!(target: "maintenance", reservation_id = id,
                    reason = %failure.detail, transient = failure.transient,
                    "active reservation repair deferred; existing evidence preserved");
                if failure.transient {
                    report.deferred_transient += 1;
                    if !cursor.retries.defer(id, Instant::now()) {
                        // Defensive fallback: retain this scan position if a
                        // future caller ever reaches admission at capacity.
                        scan_more = true;
                        break;
                    }
                } else {
                    cursor.retries.forget(id);
                }
            }
        }
        if !is_retry {
            cursor.after = id;
        }
    }
    // Only a fully consumed eligible prefix permits skipping its following
    // ineligible metadata. A write/payload limit must retain every unvisited
    // eligible ID, including one already taken from the iterator before yield.
    if !report.interrupted && last_selected.is_none_or(|id| cursor.after >= id) {
        cursor.after = selected.examined_through;
    }
    report.discovery_advanced = cursor.after > selected.started_after;
    // Discovery wraps independently of retry debt. A cooling retry must not
    // pin a completed round or restart it early while there are unvisited IDs.
    if !scan_more && !report.interrupted {
        cursor.ceiling = None;
    }
    report.retry_len = cursor.retries.len();
    report.more = scan_more || report.retry_len > 0;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::super::RESERVATION_SOURCE_SQL as SOURCE_SQL;
    use super::super::agent_reconcile::committed_artifact;
    use super::*;
    use mcp_agent_mail_db::sqlmodel_core::Value as SqlValue;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    // Keep the pre-GH#354 projection as a runtime equivalence oracle. These
    // tests execute both statements against the same real FrankenSQLite DB;
    // timing is deliberately not a unit-test assertion.
    const PREVIOUS_SOURCE_SQL: &str = "SELECT fr.id, fr.project_id, fr.agent_id, fr.path_pattern, fr.\"exclusive\", fr.reason, \
                fr.created_ts, fr.expires_ts, CAST(fr.released_ts AS TEXT) AS hot_release, \
                rr.released_ts AS ledger_release, p.slug, p.human_key, a.name, d.generation_id, fr.revision \
         FROM file_reservations fr JOIN projects p ON p.id = fr.project_id \
         JOIN agents a ON a.id = fr.agent_id AND a.project_id = fr.project_id \
         LEFT JOIN file_reservation_releases rr ON rr.reservation_id = fr.id \
         LEFT JOIN db_identity d ON d.singleton = 0 \
         WHERE fr.id = ? AND length(CAST(fr.path_pattern AS BLOB)) + length(CAST(fr.reason AS BLOB)) + \
               length(CAST(p.slug AS BLOB)) + length(CAST(p.human_key AS BLOB)) + length(CAST(a.name AS BLOB)) + \
               length(CAST(fr.created_ts AS BLOB)) + length(CAST(fr.expires_ts AS BLOB)) + \
               length(CAST(fr.\"exclusive\" AS BLOB)) + length(CAST(fr.revision AS BLOB)) + \
               COALESCE(length(CAST(fr.released_ts AS BLOB)), 0) + \
               COALESCE(length(CAST(rr.released_ts AS BLOB)), 0) + \
               COALESCE(length(CAST(d.generation_id AS BLOB)), 0) <= ?";

    fn assert_source_projection_unchanged(conn: &DbConn, id: i64) {
        let project = |sql| -> Vec<Vec<SqlValue>> {
            conn.query_sync(sql, &[id.into(), SOURCE_BYTES.into()])
                .unwrap()
                .iter()
                .map(|row| row.values().cloned().collect())
                .collect()
        };
        assert_eq!(project(SOURCE_SQL), project(PREVIOUS_SOURCE_SQL), "id={id}");
    }

    type RenewalStageHook = Box<dyn FnOnce(&DbConn, &Path)>;

    std::thread_local! {
        static CHECKOUT_PENDING: std::cell::RefCell<Option<mpsc::Sender<()>>> =
            const { std::cell::RefCell::new(None) };
        static AFTER_RENEWAL_STAGE: std::cell::RefCell<Option<RenewalStageHook>> =
            const { std::cell::RefCell::new(None) };
    }

    // Observe the actual fsynced candidate before its final source/destination
    // checks. The hook changes real SQL/files; it never supplies a source read
    // or replaces the archive publication result.
    pub(super) fn after_renewal_stage(conn: &DbConn, path: &Path) {
        if let Some(hook) = AFTER_RENEWAL_STAGE.with(|slot| slot.borrow_mut().take()) {
            hook(conn, path);
        }
    }

    // Observe a real blocked checkout without substituting its outcome.
    pub(super) async fn observe_checkout_pending<F: std::future::Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(|context| {
            let result = std::future::Future::poll(future.as_mut(), context);
            if result.is_pending() {
                CHECKOUT_PENDING.with(|slot| {
                    if let Some(sender) = slot.borrow_mut().take() {
                        let _ = sender.send(());
                    }
                });
            }
            result
        })
        .await
    }

    fn checkout_contention(change: Option<&str>, cancel: bool) {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let held = outcome(block_on(pool.acquire(cx))).unwrap();
            let worker_pool = pool.clone();
            let worker_config = config.clone();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let worker_stop = std::sync::Arc::clone(&stop);
            let (pending_tx, pending_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                CHECKOUT_PENDING.with(|slot| *slot.borrow_mut() = Some(pending_tx));
                let _activity = mcp_agent_mail_db::write_barrier::try_begin_write_activity()
                    .expect("source admission");
                let mut attempted = false;
                let result = repair_one(
                    &Cx::for_testing(),
                    &worker_pool,
                    &worker_config,
                    &source,
                    &mut attempted,
                    &worker_stop,
                    &mut ReservationArchiveState::default(),
                    &CommittedDirectories::default(),
                );
                (result, attempted)
            });
            let pending = pending_rx.recv_timeout(Duration::from_secs(5));
            // The borrower needs the same archive fence before it can return
            // its sole connection. Never let a broken candidate hang the test:
            // observe the actual repair admission, then unblock and join it.
            let borrower_archive =
                crate::ArchiveMutationGuard::try_begin_repair(&config.storage_root, || false);
            let archive_available = borrower_archive.is_ok();
            let archive_untouched = !config.storage_root.join(".git").exists();
            drop(borrower_archive);
            if let Some(sql) = change {
                held.execute_raw(sql).unwrap();
            }
            if cancel {
                stop.store(true, Ordering::Release);
            }
            drop(held);
            let (result, attempted) = worker.join().unwrap();
            pending.expect("observe the exhausted real one-connection pool");
            assert!(
                archive_available,
                "active repair holds archive admission while awaiting the borrower's database connection"
            );
            assert!(
                archive_untouched,
                "source checkout must precede archive initialization"
            );
            if change.is_some() || cancel {
                assert!(
                    result.is_err(),
                    "stale or interrupted active payload was published"
                );
                assert!(!attempted);
                assert!(!target(config).exists());
            } else {
                assert!(result.unwrap());
                assert!(attempted);
                assert_committed(cx, pool, config, 401);
                assert_eq!(pass(cx, pool, config).repaired, 0);
            }
        });
    }

    #[test]
    fn active_checkout_contention_leaves_archive_admission_available() {
        checkout_contention(None, false);
    }

    #[test]
    fn active_checkout_contention_revalidates_release_renewal_and_generation() {
        for (index, change) in [
            "INSERT INTO file_reservation_releases(reservation_id,released_ts) VALUES(401,5000000)",
            "UPDATE file_reservations SET expires_ts=expires_ts+1000000 WHERE id=401",
            "UPDATE file_reservations SET revision=revision+1 WHERE id=401",
            "UPDATE db_identity SET generation_id='ccdd' WHERE singleton=0",
        ]
        .into_iter()
        .enumerate()
        {
            // Each child owns one independent database and runs only its change.
            if isolated(Some(index)) {
                continue;
            }
            checkout_contention(Some(change), false);
        }
    }

    #[test]
    fn active_checkout_contention_observes_shutdown_before_publication() {
        checkout_contention(None, true);
    }

    // These tests deliberately hold process-global admission locks. Isolate
    // them from unrelated libtests, while bounding a regressed child's life.
    fn isolated(case: Option<usize>) -> bool {
        const CHILD: &str = "AM_TEST_ACTIVE_RESERVATION_ADMISSION_CHILD";
        const CASE: &str = "AM_TEST_ACTIVE_RESERVATION_ADMISSION_CASE";
        let thread = std::thread::current();
        let name = thread.name().expect("named libtest thread");
        if std::env::var(CHILD).as_deref() == Ok(name) {
            if let (Some(index), Ok(selected)) = (case, std::env::var(CASE)) {
                return index != selected.parse::<usize>().expect("isolated fixture index");
            }
            return false;
        }
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        if let Some(index) = case {
            // Give each independent database and archive its own stall deadline.
            command.env(CASE, index.to_string());
        } else {
            command.env_remove(CASE);
        }
        let mut child = command
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn isolated active reservation test");
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut expired = false;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                expired = true;
                let _ = child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !expired && output.status.success() && stdout.contains("1 passed; 0 failed"),
            "isolated {name} case={case:?} failed (timeout={expired}): {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        true
    }

    fn fixture(test: impl FnOnce(&Cx, &DbPool, &Config)) {
        if isolated(None) {
            return;
        }
        mcp_agent_mail_core::config::with_isolated_default_storage_root_for_test(|_| {
            let temp = tempfile::tempdir().unwrap();
            let config = Config {
                database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                    &temp.path().join("mail.sqlite3"),
                ),
                storage_root: temp.path().join("archive"),
                ..Default::default()
            };
            fs::create_dir_all(&config.storage_root).unwrap();
            let pool = mcp_agent_mail_db::create_pool(&mcp_agent_mail_db::DbPoolConfig {
                database_url: config.database_url.clone(),
                storage_root: Some(config.storage_root.clone()),
                min_connections: 1,
                max_connections: 1,
                ..Default::default()
            })
            .unwrap();
            let cx = Cx::for_testing();
            let conn = outcome(block_on(pool.acquire(&cx))).unwrap();
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(71, 'project', '/project', 1)").unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(81, 71, 'BlueLake', 'test', 'test', 1, 1)").unwrap();
            conn.execute_raw(
                "INSERT OR REPLACE INTO db_identity(singleton, generation_id) VALUES(0, 'aabb')",
            )
            .unwrap();
            let expires = mcp_agent_mail_db::now_micros() + 3_600_000_000;
            conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES(401, 71, 81, 'src/*.rs', 1, 'active-test', 1000000, {expires}, NULL)")).unwrap();
            drop(conn);
            test(&cx, &pool, &config);
        });
    }

    fn target(config: &Config) -> std::path::PathBuf {
        config
            .storage_root
            .join("projects/project/file_reservations/id-401-gaabb.json")
    }

    #[test]
    fn embedded_grant_bypasses_only_grace_and_replays_current_authority() {
        fixture(|cx, pool, config| {
            let created = mcp_agent_mail_db::now_micros();
            let expires = created + 3_600_000_000;
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(&format!(
                "UPDATE file_reservations SET created_ts={created}, expires_ts={expires} WHERE id=401"
            )).unwrap();
            drop(conn);
            let captured = FileReservationRow {
                id: Some(401),
                project_id: 71,
                agent_id: 81,
                path_pattern: "src/*.rs".into(),
                exclusive: 1,
                reason: "active-test".into(),
                created_ts: created,
                expires_ts: expires,
                released_ts: None,
                revision: 0,
            };
            assert!(
                read_source(cx, pool, 401).unwrap().is_none(),
                "maintenance retains its grace"
            );
            assert!(reconcile_mailbox_reservation(cx, pool, config, &captured, "ccdd").is_err());
            assert!(!target(config).exists());

            let pressure = &mcp_agent_mail_core::global_metrics()
                .system
                .disk_pressure_level;
            let previous = pressure.load();
            pressure.set(mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64());
            let refused = reconcile_mailbox_reservation(cx, pool, config, &captured, "aabb");
            pressure.set(previous);
            assert!(
                refused.is_err(),
                "disk-critical publication is not a durable grant"
            );
            assert!(!target(config).exists());

            let publication = crate::recovery::with_competing_publisher(|| {
                reconcile_mailbox_reservation(cx, pool, config, &captured, "aabb")
            });
            assert_eq!(publication.unwrap(), Some(true));
            let bytes = fs::read(target(config)).unwrap();
            let artifact: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(artifact["id"], 401);
            assert_eq!(artifact["agent"], "BlueLake");
            assert_eq!(artifact["path_pattern"], "src/*.rs");
            assert_eq!(
                artifact["created_ts"],
                mcp_agent_mail_db::micros_to_iso(created)
            );
            assert_eq!(
                artifact["expires_ts"],
                mcp_agent_mail_db::micros_to_iso(expires)
            );
            assert_eq!(artifact["db_generation"], "aabb");
            assert_eq!(
                reconcile_mailbox_reservation(cx, pool, config, &captured, "aabb").unwrap(),
                Some(false)
            );

            // A release committed after the receipt must win even before its
            // terminal artifact is published. The old grant cannot be replayed.
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(&format!(
                "INSERT INTO file_reservation_releases(reservation_id,released_ts) VALUES(401,{})",
                mcp_agent_mail_db::now_micros(),
            ))
            .unwrap();
            drop(conn);
            assert_eq!(
                reconcile_mailbox_reservation(cx, pool, config, &captured, "aabb").unwrap(),
                None
            );
            assert_eq!(fs::read(target(config)).unwrap(), bytes);
        });
    }

    fn pass(cx: &Cx, pool: &DbPool, config: &Config) -> ActiveReservationReport {
        reconcile_active_reservations(
            cx,
            pool,
            config,
            &mut ActiveReservationCursor::default(),
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    fn query_only(conn: &DbConn) -> i64 {
        conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
            .get_as::<i64>(0)
            .unwrap()
    }

    #[test]
    fn active_source_point_lookup_preserves_projection_with_unrelated_history() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let expires = mcp_agent_mail_db::now_micros() + 3_600_000_000;
            conn.execute_sync(
                "UPDATE file_reservations SET expires_ts = ? WHERE id = 401",
                &[expires.into()],
            )
            .unwrap();
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(72, 'other-project', '/other-project', 1)").unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(82, 72, 'RedFox', 'test', 'test', 1, 1)").unwrap();
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            for start in (1_000..3_048).step_by(128) {
                let reservations = (start..start + 128)
                    .map(|id| {
                        format!(
                            "({id},72,82,'other/*.rs',1,'unrelated history',1000000,9000000,NULL)"
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                conn.execute_raw(&format!(
                    "INSERT INTO file_reservations(id,project_id,agent_id,path_pattern,\"exclusive\",reason,created_ts,expires_ts,released_ts) VALUES {reservations}"
                )).unwrap();
                let releases = (start..start + 128)
                    .step_by(2)
                    .map(|id| format!("({id},5000000)"))
                    .collect::<Vec<_>>()
                    .join(",");
                conn.execute_raw(&format!(
                    "INSERT INTO file_reservation_releases(reservation_id,released_ts) VALUES {releases}"
                )).unwrap();
            }
            conn.execute_raw("COMMIT").unwrap();

            for id in [401, 1_000, 1_001, 3_047, 9_999] {
                assert_source_projection_unchanged(&conn, id);
            }
            let source = read_source_connection(&conn, 401).unwrap().unwrap();
            assert_eq!(
                (source.id, source.project_id, source.agent_id),
                (401, 71, 81)
            );
            assert_eq!(source.slug, "project");
            assert_eq!(source.generation, "aabb");
            assert_eq!(
                source.artifact,
                json!({
                    "id": 401, "project": "/project", "agent": "BlueLake",
                    "path_pattern": "src/*.rs", "exclusive": true, "reason": "active-test", "revision": 0,
                    "created_ts": mcp_agent_mail_db::micros_to_iso(1_000_000),
                    "expires_ts": mcp_agent_mail_db::micros_to_iso(expires),
                    "db_generation": "aabb",
                })
            );
            assert!(read_source_connection(&conn, 1_000).unwrap().is_none());
            assert!(read_source_connection(&conn, 1_001).unwrap().is_none());
            assert!(!read_source_connection(&conn, 9_999).unwrap_err().transient);
            assert!(!config.storage_root.join(".git").exists());
        });
    }

    #[test]
    fn active_source_point_lookup_preserves_byte_bound_holder_and_release_authority() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let expires = mcp_agent_mail_db::now_micros() + 3_600_000_000;
            conn.execute_sync(
                "UPDATE file_reservations SET expires_ts = ? WHERE id = 401",
                &[expires.into()],
            )
            .unwrap();
            // Account for every projected source byte independently of the
            // SQL expression. A multibyte prefix distinguishes BLOB length
            // from character count at the exact inclusive boundary.
            let fixed_bytes = [
                "src/*.rs", "project", "/project", "BlueLake", "1000000", "1", "aabb", "0",
            ]
            .into_iter()
            .map(str::len)
            .sum::<usize>()
                + expires.to_string().len();
            let reason_bytes = usize::try_from(SOURCE_BYTES).unwrap() - fixed_bytes;
            let mut reason = format!("é{}", "x".repeat(reason_bytes - "é".len()));
            conn.execute_sync(
                "UPDATE file_reservations SET reason = ? WHERE id = 401",
                &[reason.clone().into()],
            )
            .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            assert_eq!(
                read_source_connection(&conn, 401)
                    .unwrap()
                    .unwrap()
                    .artifact["reason"],
                reason
            );
            reason.push('x');
            conn.execute_sync(
                "UPDATE file_reservations SET reason = ? WHERE id = 401",
                &[reason.into()],
            )
            .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            let oversized = read_source_connection(&conn, 401).unwrap_err();
            assert!(!oversized.transient);
            assert!(oversized.detail.contains("oversized"));
            conn.execute_raw("UPDATE file_reservations SET reason = 'active-test' WHERE id = 401")
                .unwrap();

            // The agent exists, but belongs to another project. Neither the
            // old nor new join can authorize it as this reservation's holder.
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(72, 'other-project', '/other-project', 1)").unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(82, 72, 'RedFox', 'test', 'test', 1, 1)").unwrap();
            conn.execute_raw("UPDATE file_reservations SET agent_id = 82 WHERE id = 401")
                .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            assert!(!read_source_connection(&conn, 401).unwrap_err().transient);
            conn.execute_raw(
                "UPDATE file_reservations SET agent_id = 81, released_ts = 5000000 WHERE id = 401",
            )
            .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            assert!(read_source_connection(&conn, 401).unwrap().is_none());
            conn.execute_raw("UPDATE file_reservations SET released_ts = 'invalid' WHERE id = 401")
                .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            assert!(
                read_source_connection(&conn, 401)
                    .unwrap_err()
                    .detail
                    .contains("malformed reservation release timestamp")
            );
            conn.execute_raw("UPDATE file_reservations SET released_ts = NULL WHERE id = 401")
                .unwrap();
            conn.execute_raw("INSERT INTO file_reservation_releases(reservation_id,released_ts) VALUES(401,5000000)").unwrap();
            assert_source_projection_unchanged(&conn, 401);
            assert!(read_source_connection(&conn, 401).unwrap().is_none());
            conn.execute_raw(
                "UPDATE file_reservation_releases SET released_ts = 0 WHERE reservation_id = 401",
            )
            .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            assert!(
                read_source_connection(&conn, 401)
                    .unwrap_err()
                    .detail
                    .contains("malformed reservation release ledger")
            );
            assert!(!config.storage_root.join(".git").exists());
        });
    }

    #[test]
    fn mailbox_scale_active_repair_converges_with_bounded_source_queries() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            super::super::tests::seed_reservation_history(&conn, 71, 81, 401);
            let active = [401, 1024, 2048, 3072, 4096, 5120, 6144, 8192, 9482];
            let expires = mcp_agent_mail_db::now_micros() + 3_600_000_000;
            conn.execute_raw(&format!(
                "UPDATE file_reservations SET expires_ts={expires} \
                 WHERE id IN (1024,2048,3072,4096,5120,6144,8192,9482)"
            ))
            .unwrap();
            drop(conn);
            let mut cursor = ActiveReservationCursor::default();
            for round in 0..2 {
                super::super::tests::reset_reservation_source_queries();
                let started = Instant::now();
                let (mut passes, mut scanned, mut repaired, mut unchanged) = (0, 0, 0, 0);
                loop {
                    let report = reconcile_active_reservations(
                        cx,
                        pool,
                        config,
                        &mut cursor,
                        &AtomicBool::new(false),
                    )
                    .unwrap();
                    passes += 1;
                    scanned += report.scanned;
                    repaired += report.repaired;
                    unchanged += report.unchanged;
                    assert_eq!((report.deferred, report.retry_len), (0, 0), "{report:?}");
                    assert!(report.scanned <= IDS_PER_PASS as usize);
                    assert!(report.attempted <= WRITES_PER_PASS);
                    assert!(passes <= 80, "finite discovery round did not converge");
                    if !report.more {
                        break;
                    }
                }
                let queries = super::super::tests::reservation_source_queries();
                assert_eq!(scanned, active.len());
                assert_eq!(repaired, if round == 0 { active.len() } else { 0 });
                assert_eq!(unchanged, if round == 0 { 0 } else { active.len() });
                // Initial observation plus two fresh publication rechecks for
                // repairs; already committed rows need no recheck at all.
                // Expired history must never cause a source payload lookup.
                assert_eq!(queries, active.len() * if round == 0 { 3 } else { 1 });
                eprintln!(
                    "GH354 active round={round} reservations=9482 passes={passes} \
                     source_queries={queries} repaired={repaired} unchanged={unchanged} \
                     wall_us={}",
                    started.elapsed().as_micros()
                );
                for id in active {
                    assert_committed(cx, pool, config, id);
                }
            }
        });
    }

    #[test]
    fn active_failed_source_queries_replace_reader_and_resume_real_publication() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            for during_publication in [false, true] {
                let before = fs::read(target(config)).ok();
                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                // Make the actual source SELECT fail, without changing any
                // lease row. A connection-local marker proves that recovery
                // does not just hand the failed one-slot reader back again.
                conn.execute_raw("BEGIN IMMEDIATE").unwrap();
                conn.execute_raw(
                    "ALTER TABLE file_reservation_releases RENAME TO retained_release_ledger",
                )
                .unwrap();
                conn.execute_raw("COMMIT").unwrap();
                conn.execute_raw("PRAGMA query_only = ON").unwrap();
                assert_eq!(query_only(&conn), 1);
                drop(conn);
                let mut attempted = false;
                let failure = if during_publication {
                    repair_one(
                        cx,
                        pool,
                        config,
                        &source,
                        &mut attempted,
                        &AtomicBool::new(false),
                        &mut ReservationArchiveState::default(),
                        &CommittedDirectories::default(),
                    )
                    .unwrap_err()
                } else {
                    read_source(cx, pool, 401).unwrap_err()
                };
                assert!(failure.transient, "{failure:?}");
                assert!(!attempted, "a failed live source cannot publish a lease");
                assert_eq!(fs::read(target(config)).ok(), before);

                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                assert_eq!(
                    query_only(&conn),
                    0,
                    "the failed reader must be detached in both source-read phases"
                );
                conn.execute_raw("BEGIN IMMEDIATE").unwrap();
                conn.execute_raw(
                    "ALTER TABLE retained_release_ledger RENAME TO file_reservation_releases",
                )
                .unwrap();
                conn.execute_raw("COMMIT").unwrap();
                drop(conn);
                assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
                let report = pass(cx, pool, config);
                assert_eq!(report.deferred, 0);
                assert_eq!(report.repaired, usize::from(before.is_none()));
                assert_committed(cx, pool, config, 401);
            }
        });
    }

    #[test]
    fn active_successful_or_conflicting_source_keeps_healthy_reader() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            for conflicting in [false, true] {
                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                if conflicting {
                    conn.execute_raw(
                        "UPDATE db_identity SET generation_id = 'invalid/generation' WHERE singleton = 0",
                    )
                    .unwrap();
                }
                conn.execute_raw("PRAGMA query_only = ON").unwrap();
                drop(conn);
                let result = read_source(cx, pool, 401);
                if conflicting {
                    let failure = result.unwrap_err();
                    assert!(
                        !failure.transient,
                        "invalid authority is not a reader failure"
                    );
                    assert!(failure.detail.contains("generation is invalid"));
                } else {
                    assert_eq!(result.unwrap().unwrap(), source);
                }
                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                assert_eq!(
                    query_only(&conn),
                    1,
                    "successful SQL must not churn the pool"
                );
                conn.execute_raw("PRAGMA query_only = OFF").unwrap();
                if conflicting {
                    conn.execute_raw(
                        "UPDATE db_identity SET generation_id = 'aabb' WHERE singleton = 0",
                    )
                    .unwrap();
                }
                drop(conn);
                assert!(!target(config).exists());
            }
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
            assert_eq!(pass(cx, pool, config).repaired, 1);
            assert_committed(cx, pool, config, 401);
        });
    }

    #[test]
    fn missing_active_lease_is_committed_without_mutating_the_database_or_aliases() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let archive = crate::ensure_archive(config, &source.slug).unwrap();
            // Existing aliases and other generations are not targets of repair.
            let foreign = archive.root.join("file_reservations/id-401-gccdd.json");
            crate::ensure_parent_dir(&foreign).unwrap();
            fs::write(&foreign, b"retained foreign-generation evidence").unwrap();
            let report = pass(cx, pool, config);
            assert_eq!(
                (report.scanned, report.repaired, report.deferred),
                (1, 1, 0)
            );
            let path = target(config);
            assert_eq!(
                read_artifact(&path).unwrap().unwrap().value,
                source.artifact
            );
            assert_eq!(
                fs::read(&foreign).unwrap(),
                b"retained foreign-generation evidence"
            );
            let files = fs::read_dir(path.parent().unwrap()).unwrap().count();
            assert_eq!(files, 2, "no digest or legacy alias is manufactured");
            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().target().unwrap();
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            assert_eq!(
                committed_artifact(&repo, Some(&tree), &relative)
                    .unwrap()
                    .unwrap()
                    .value,
                source.artifact
            );
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
            let repeated = pass(cx, pool, config);
            assert_eq!((repeated.repaired, repeated.unchanged), (0, 1));
            assert_eq!(repo.head().unwrap().target().unwrap(), head);
        });
    }

    #[test]
    fn a_pass_reads_each_committed_directory_once_and_still_sees_a_lost_lease() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let archive = crate::ensure_archive(config, &source.slug).unwrap();
            let repo = Repository::open(&archive.repo_root).unwrap();
            let before = repo.head().unwrap().target().unwrap();
            let directories = CommittedDirectories::default();
            let check = || {
                let mut attempted = false;
                let repaired = repair_one(
                    cx,
                    pool,
                    config,
                    &source,
                    &mut attempted,
                    &AtomicBool::new(false),
                    &mut ReservationArchiveState::default(),
                    &directories,
                )
                .unwrap();
                (repaired, attempted)
            };
            assert_eq!(check(), (true, true));
            assert_eq!(check(), (false, false));
            let reads = directories.reads();
            assert_eq!(check(), (false, false));
            assert_eq!(directories.reads(), reads);
            // HEAD is looked at again for every lease.
            repo.head()
                .unwrap()
                .set_target(before, "lose the lease")
                .unwrap();
            assert_eq!(check(), (true, true));
            assert_committed(cx, pool, config, 401);
            assert_eq!(check(), (false, false));
        });
    }

    #[test]
    fn a_healthy_lease_needs_no_lock_and_any_damage_takes_the_locked_path() {
        fixture(|cx, pool, config| {
            assert_eq!(pass(cx, pool, config).repaired, 1);
            // Another writer owns the archive during the whole pass.
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let owner = std::thread::spawn(move || {
                crate::with_archive_snapshot_publication_fence(|| {
                    ready_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(10))
                })
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let healthy = pass(cx, pool, config);
            let path = target(config);
            let bytes = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            let lost = pass(cx, pool, config);
            let _ = release_tx.send(());
            assert!(owner.join().unwrap().is_ok(), "a check waited for the lock");
            assert_eq!(
                (healthy.scanned, healthy.unchanged, healthy.deferred),
                (1, 1, 0)
            );
            assert_eq!(
                (lost.unchanged, lost.deferred_transient, lost.repaired),
                (0, 1, 0)
            );
            fs::write(&path, &bytes).unwrap();

            // One observation notices every change made after it began.
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let mut observation = Observation::default();
            let mut holds = |source: &Source| {
                observation.holds(config, source, &mut ReservationArchiveState::default())
            };
            assert!(holds(&source));
            let mut longer = bytes.clone();
            longer.push(b'\n');
            fs::write(&path, &longer).unwrap();
            assert!(!holds(&source), "the file differs from HEAD");
            fs::write(&path, &bytes).unwrap();
            assert!(holds(&source));

            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            let before = head.parent_id(0).unwrap();
            let point_to = |commit| {
                let mut branch = repo.head().unwrap();
                branch.set_target(commit, "move HEAD").unwrap();
            };
            point_to(before);
            assert!(!holds(&source), "HEAD lost the lease");
            point_to(head.id());
            assert!(holds(&source));

            let project = config.storage_root.join("projects/project/project.json");
            fs::write(&project, br#"{"slug":"project","human_key":"/other"}"#).unwrap();
            assert!(!holds(&source), "the folder belongs to another project");
            fs::write(&project, br#"{"slug":"project","human_key":"/project"}"#).unwrap();
            assert!(holds(&source));

            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE file_reservations SET revision=revision+1 WHERE id=401")
                .unwrap();
            drop(conn);
            assert!(!holds(&read_source(cx, pool, 401).unwrap().unwrap()));
            assert_eq!(pass(cx, pool, config).repaired, 1);
            assert_committed(cx, pool, config, 401);
        });
    }

    #[test]
    fn released_expired_and_in_flight_grants_are_not_recreated() {
        for change in [
            "UPDATE file_reservations SET released_ts=5000000 WHERE id=401",
            "INSERT INTO file_reservation_releases(reservation_id, released_ts) VALUES(401, 5000000)",
            "UPDATE file_reservations SET expires_ts=9000000 WHERE id=401",
            "UPDATE file_reservations SET created_ts={now} WHERE id=401",
        ] {
            fixture(|cx, pool, config| {
                // The in-flight grant is stamped as the fixture runs: stamped
                // before the earlier fixtures, a slow host aged it past
                // GRANT_GRACE_US and the pass repaired it.
                let change = change.replace("{now}", &mcp_agent_mail_db::now_micros().to_string());
                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                conn.execute_raw(&change).unwrap();
                drop(conn);
                let report = pass(cx, pool, config);
                assert_eq!(report.repaired, 0, "{change}");
                assert!(!target(config).exists());
            });
        }
    }

    #[test]
    fn captured_active_state_cannot_override_a_release_renewal_or_new_generation() {
        for change in [
            "INSERT INTO file_reservation_releases(reservation_id, released_ts) VALUES(401, 5000000)",
            "UPDATE file_reservations SET expires_ts=expires_ts+1000000 WHERE id=401",
            "UPDATE file_reservations SET revision=revision+1 WHERE id=401",
            "UPDATE db_identity SET generation_id='ccdd' WHERE singleton=0",
        ] {
            fixture(|cx, pool, config| {
                let captured = read_source(cx, pool, 401).unwrap().unwrap();
                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                conn.execute_raw(change).unwrap();
                drop(conn);
                let mut attempted = false;
                assert!(
                    repair_one(
                        cx,
                        pool,
                        config,
                        &captured,
                        &mut attempted,
                        &AtomicBool::new(false),
                        &mut ReservationArchiveState::default(),
                        &CommittedDirectories::default(),
                    )
                    .is_err()
                );
                assert!(!attempted);
                assert!(!target(config).exists());
            });
        }
    }

    #[test]
    fn committed_terminal_evidence_survives_worktree_loss() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let archive = crate::ensure_archive(config, &source.slug).unwrap();
            let path = target(config);
            crate::ensure_parent_dir(&path).unwrap();
            let mut terminal = source.artifact.clone();
            terminal["released_ts"] = json!("1970-01-01T00:00:05Z");
            let bytes = serde_json::to_vec_pretty(&terminal).unwrap();
            fs::write(&path, &bytes).unwrap();
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap();
            crate::commit_paths_with_retry(
                &archive.repo_root,
                config,
                "fixture: release",
                &[&relative],
            )
            .unwrap();
            let retained = config.storage_root.join("retained-terminal.json");
            fs::rename(&path, &retained).unwrap();
            let repo = Repository::open(&archive.repo_root).unwrap();
            let head = repo.head().unwrap().target().unwrap();
            let report = pass(cx, pool, config);
            assert_eq!((report.repaired, report.deferred), (0, 1));
            assert_eq!((report.deferred_transient, report.retry_len), (0, 0));
            assert!(!path.exists());
            assert_eq!(fs::read(retained).unwrap(), bytes);
            assert_eq!(repo.head().unwrap().target().unwrap(), head);
        });
    }

    #[test]
    fn create_only_publication_cannot_clobber_a_racing_terminal_writer() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lease.json");
        let terminal = b"{\"released_ts\": 123}";
        // The writer arrives after the repair's earlier absence observation.
        assert!(!path.exists());
        fs::write(&path, terminal).unwrap();
        assert!(publish_missing(&path, b"{\"released_ts\": null}").is_err());
        assert_eq!(fs::read(path).unwrap(), terminal);
    }

    #[test]
    fn interrupted_publication_and_lost_renewal_both_converge_without_client_traffic() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let archive = crate::ensure_archive(config, &source.slug).unwrap();
            let path = target(config);
            let mut value = source.artifact.clone();
            value["operator_note"] = json!("retain exact surviving formatting");
            let bytes = serde_json::to_vec(&value).unwrap();
            publish_missing(&path, &bytes).unwrap();
            assert_eq!(pass(cx, pool, config).repaired, 1);
            assert_eq!(fs::read(&path).unwrap(), bytes);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET expires_ts=expires_ts+1000000 WHERE id=401",
            )
            .unwrap();
            drop(conn);
            let renewed = read_source(cx, pool, 401).unwrap().unwrap();
            let repo = Repository::open(&archive.repo_root).unwrap();
            let before = repo.head().unwrap().target().unwrap();
            let report = pass(cx, pool, config);
            assert_eq!(
                (report.attempted, report.repaired, report.deferred),
                (1, 1, 0)
            );
            value["expires_ts"] = renewed.artifact["expires_ts"].clone();
            let repaired = read_artifact(&path).unwrap().unwrap();
            assert_eq!(repaired.value, value, "renewal changes only the expiry");
            assert_ne!(repaired.bytes, bytes);
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            assert_eq!(
                committed_artifact(&repo, Some(&tree), &relative)
                    .unwrap()
                    .unwrap()
                    .bytes,
                repaired.bytes,
            );
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), renewed);
            let repaired_head = repo.head().unwrap().target().unwrap();
            assert_ne!(repaired_head, before);
            let repeated = pass(cx, pool, config);
            assert_eq!((repeated.unchanged, repeated.repaired), (1, 0));
            assert_eq!(repo.head().unwrap().target().unwrap(), repaired_head);

            // A renewed HEAD alone is not complete when the working artifact
            // still has its pre-renewal bytes (for example after restoration).
            fs::write(&path, &bytes).unwrap();
            assert_eq!(pass(cx, pool, config).repaired, 1);
            assert_eq!(fs::read(path).unwrap(), repaired.bytes);
        });
    }

    #[test]
    fn lost_intent_revisions_converge_at_the_same_expiry_and_reject_delayed_writers() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET \"exclusive\"=0, reason='observing', revision=1 WHERE id=401",
            )
            .unwrap();
            drop(conn);
            let first = read_source(cx, pool, 401).unwrap().unwrap();
            let archive = crate::ensure_archive(config, &first.slug).unwrap();
            let path = target(config);
            let mut value = first.artifact.clone();
            value["operator_note"] = json!("keep independent metadata");
            publish_missing(&path, &serde_json::to_vec(&value).unwrap()).unwrap();
            assert_eq!(pass(cx, pool, config).repaired, 1);

            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET \"exclusive\"=1, reason='editing', revision=2 WHERE id=401",
            )
            .unwrap();
            drop(conn);
            let exclusive = read_source(cx, pool, 401).unwrap().unwrap();
            assert_eq!(
                exclusive.artifact["expires_ts"],
                first.artifact["expires_ts"]
            );
            let report = pass(cx, pool, config);
            assert_eq!(
                (report.attempted, report.repaired, report.deferred),
                (1, 1, 0)
            );
            let repaired = read_artifact(&path).unwrap().unwrap();
            assert_eq!(repaired.value["revision"], 2);
            assert_eq!(repaired.value["exclusive"], true);
            assert_eq!(repaired.value["reason"], "editing");
            assert_eq!(repaired.value["expires_ts"], first.artifact["expires_ts"]);
            assert_eq!(repaired.value["operator_note"], "keep independent metadata");
            let repo = Repository::open(&archive.repo_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap();
            assert_eq!(
                committed_artifact(&repo, Some(&tree), &relative)
                    .unwrap()
                    .unwrap()
                    .bytes,
                repaired.bytes,
            );
            assert!(
                crate::write_file_reservation_record(&archive, config, &first.artifact).is_err()
            );
            assert_eq!(fs::read(&path).unwrap(), repaired.bytes);
            let repeated = pass(cx, pool, config);
            assert_eq!((repeated.unchanged, repeated.repaired), (1, 0));

            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET \"exclusive\"=0, reason='observing again', revision=3 WHERE id=401",
            )
            .unwrap();
            drop(conn);
            assert_eq!(pass(cx, pool, config).repaired, 1);
            let downgraded = read_artifact(&path).unwrap().unwrap();
            assert_eq!(downgraded.value["revision"], 3);
            assert_eq!(downgraded.value["exclusive"], false);
            assert_eq!(downgraded.value["reason"], "observing again");
            assert_eq!(downgraded.value["expires_ts"], first.artifact["expires_ts"]);
            assert_eq!(
                downgraded.value["operator_note"],
                "keep independent metadata"
            );
            assert!(
                crate::write_file_reservation_record(&archive, config, &exclusive.artifact)
                    .is_err()
            );
            assert_eq!(fs::read(path).unwrap(), downgraded.bytes);
        });
    }

    #[test]
    fn active_repair_preserves_equal_newer_and_malformed_revision_evidence() {
        for (index, revision) in [json!(2), json!(3), json!(-1), json!("1"), Value::Null]
            .into_iter()
            .enumerate()
        {
            if isolated(Some(index)) {
                continue;
            }
            fixture(|cx, pool, config| {
                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                conn.execute_raw("UPDATE file_reservations SET revision=2 WHERE id=401")
                    .unwrap();
                drop(conn);
                let source = read_source(cx, pool, 401).unwrap().unwrap();
                let archive = crate::ensure_archive(config, &source.slug).unwrap();
                let path = target(config);
                let mut value = source.artifact.clone();
                value["exclusive"] = json!(false);
                value["reason"] = json!("unproven intent");
                value["revision"] = revision.clone();
                let bytes = serde_json::to_vec(&value).unwrap();
                publish_missing(&path, &bytes).unwrap();
                let repo = Repository::open(&archive.repo_root).unwrap();
                let head = repo.head().ok().and_then(|head| head.target());
                let report = pass(cx, pool, config);
                assert_eq!(
                    (report.attempted, report.repaired, report.deferred),
                    (0, 0, 1)
                );
                assert_eq!(fs::read(path).unwrap(), bytes, "{revision}");
                assert_eq!(repo.head().ok().and_then(|head| head.target()), head);
                assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
            });
        }
    }

    fn seed_lost_renewal(cx: &Cx, pool: &DbPool, config: &Config) -> Source {
        let source = read_source(cx, pool, 401).unwrap().unwrap();
        let archive = crate::ensure_archive(config, &source.slug).unwrap();
        let path = target(config);
        publish_missing(&path, &serde_json::to_vec(&source.artifact).unwrap()).unwrap();
        let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap();
        crate::commit_paths_with_retry(
            &archive.repo_root,
            config,
            "fixture: original grant",
            &[&relative],
        )
        .unwrap();
        let conn = outcome(block_on(pool.acquire(cx))).unwrap();
        conn.execute_raw("UPDATE file_reservations SET expires_ts=expires_ts+1000000 WHERE id=401")
            .unwrap();
        drop(conn);
        read_source(cx, pool, 401).unwrap().unwrap()
    }

    #[test]
    fn lost_renewals_share_the_four_write_budget_and_finish_the_round() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..=409 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) SELECT {id}, project_id, agent_id, 'src/{id}.rs', \"exclusive\", reason, created_ts, expires_ts, NULL FROM file_reservations WHERE id=401")).unwrap();
            }
            drop(conn);
            let archive = crate::ensure_archive(config, "project").unwrap();
            let mut paths = Vec::new();
            for id in 401..=409 {
                let source = read_source(cx, pool, id).unwrap().unwrap();
                let path = archive
                    .root
                    .join("file_reservations")
                    .join(reservation_artifact_filename(Some("aabb"), id));
                publish_missing(&path, &serde_json::to_vec(&source.artifact).unwrap()).unwrap();
                paths.push(crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap());
            }
            crate::commit_paths_with_retry(
                &archive.repo_root,
                config,
                "fixture: original grant batch",
                &paths.iter().map(String::as_str).collect::<Vec<_>>(),
            )
            .unwrap();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE file_reservations SET expires_ts=expires_ts+1000000 WHERE id BETWEEN 401 AND 409")
                .unwrap();
            drop(conn);
            let mut cursor = ActiveReservationCursor::default();
            for expected in [4, 4, 1] {
                let report = reconcile_active_reservations(
                    cx,
                    pool,
                    config,
                    &mut cursor,
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!(
                    (report.attempted, report.repaired, report.deferred),
                    (expected, expected, 0)
                );
                assert!(report.scanned <= usize::try_from(IDS_PER_PASS).unwrap());
                assert_eq!(report.more, expected == 4);
            }
            for id in 401..=409 {
                assert_committed(cx, pool, config, id);
            }
            let repo = Repository::open(&archive.repo_root).unwrap();
            let head = repo.head().unwrap().target().unwrap();
            let repeated = pass(cx, pool, config);
            assert_eq!(
                (repeated.unchanged, repeated.attempted, repeated.repaired),
                (9, 0, 0)
            );
            assert_eq!(repo.head().unwrap().target().unwrap(), head);
        });
    }

    #[test]
    fn renewal_refuses_terminal_newer_foreign_or_conflicting_surviving_evidence() {
        for (index, field) in [
            "released_ts",
            "expires_ts",
            "db_generation",
            "project",
            "agent",
            "agent_name",
            "path_pattern",
            "created_ts",
            "exclusive",
            "reason",
            "missing_expiry",
            "malformed",
        ]
        .into_iter()
        .enumerate()
        {
            if isolated(Some(index)) {
                continue;
            }
            fixture(|cx, pool, config| {
                let source = seed_lost_renewal(cx, pool, config);
                let path = target(config);
                let mut value = read_artifact(&path).unwrap().unwrap().value;
                match field {
                    "released_ts" => value[field] = json!("1970-01-01T00:00:05Z"),
                    "expires_ts" => {
                        value[field] = json!(timestamp(&source.artifact[field]).unwrap() + 1)
                    }
                    "db_generation" => value[field] = json!("ccdd"),
                    "project" => value[field] = json!("/other-project"),
                    "agent" | "agent_name" => value[field] = json!("RedFox"),
                    "path_pattern" => value[field] = json!("other/*.rs"),
                    "created_ts" => value[field] = json!(2_000_000),
                    "exclusive" => value[field] = json!(false),
                    "reason" => value[field] = json!("different reservation intent"),
                    "missing_expiry" => value["expires_ts"] = Value::Null,
                    "malformed" => {}
                    _ => unreachable!(),
                }
                let bytes = if field == "malformed" {
                    b"{not valid reservation JSON".to_vec()
                } else {
                    serde_json::to_vec(&value).unwrap()
                };
                fs::write(&path, &bytes).unwrap();
                let repo = Repository::open(&config.storage_root).unwrap();
                let head = repo.head().unwrap().target().unwrap();
                let report = pass(cx, pool, config);
                assert_eq!(
                    (report.attempted, report.repaired, report.deferred),
                    (0, 0, 1),
                    "{field}"
                );
                assert_eq!(fs::read(path).unwrap(), bytes, "{field}");
                assert_eq!(repo.head().unwrap().target().unwrap(), head, "{field}");
                assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
            });
        }
    }

    #[test]
    fn renewal_preserves_conflicting_intent_that_survives_only_in_head() {
        fixture(|cx, pool, config| {
            let source = seed_lost_renewal(cx, pool, config);
            let archive = crate::ensure_archive(config, &source.slug).unwrap();
            let path = target(config);
            let working = read_artifact(&path).unwrap().unwrap();
            let mut conflicting = working.value;
            conflicting["reason"] = json!("different committed reservation intent");
            fs::write(&path, serde_json::to_vec(&conflicting).unwrap()).unwrap();
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap();
            crate::commit_paths_with_retry(
                &archive.repo_root,
                config,
                "fixture: committed intent conflicts",
                &[&relative],
            )
            .unwrap();
            fs::write(&path, &working.bytes).unwrap();
            let repo = Repository::open(&archive.repo_root).unwrap();
            let head = repo.head().unwrap().target().unwrap();
            let report = pass(cx, pool, config);
            assert_eq!(
                (report.attempted, report.repaired, report.deferred),
                (0, 0, 1)
            );
            assert_eq!(fs::read(path).unwrap(), working.bytes);
            assert_eq!(repo.head().unwrap().target().unwrap(), head);
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
        });
    }

    #[test]
    fn staged_renewal_observes_independent_source_commits_and_preserves_archive_winners() {
        for (index, change) in [
            "release",
            "renewal",
            "revision",
            "generation",
            "terminal_file",
            "newer_file",
            "cancel",
        ]
        .into_iter()
        .enumerate()
        {
            if isolated(Some(index)) {
                continue;
            }
            fixture(|cx, pool, config| {
                let source = seed_lost_renewal(cx, pool, config);
                let path = target(config);
                let before = fs::read(&path).unwrap();
                let repo = Repository::open(&config.storage_root).unwrap();
                let head = repo.head().unwrap().target().unwrap();
                let mut winner = source.artifact.clone();
                if change == "terminal_file" {
                    winner["released_ts"] = json!("1970-01-01T00:00:05Z");
                } else {
                    winner["expires_ts"] =
                        json!(timestamp(&source.artifact["expires_ts"]).unwrap() + 1);
                }
                let winner_bytes = serde_json::to_vec(&winner).unwrap();
                let expected = if change.ends_with("_file") {
                    winner_bytes.clone()
                } else {
                    before
                };
                let database = pool.sqlite_path().to_string();
                let stop = std::sync::Arc::new(AtomicBool::new(false));
                let stop_after_stage = std::sync::Arc::clone(&stop);
                AFTER_RENEWAL_STAGE.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move |held, path| {
                        // The repair already read through this retained native
                        // connection. An independent writer must invalidate that
                        // observation before the final publication check.
                        assert!(read_source_connection(held, 401).unwrap().is_some());
                        if change == "cancel" {
                            stop_after_stage.store(true, Ordering::Release);
                            return;
                        }
                        if change.ends_with("_file") {
                            fs::write(path, &winner_bytes).unwrap();
                            return;
                        }
                        let writer = DbConn::open_file(&database).unwrap();
                        writer.execute_raw("BEGIN IMMEDIATE").unwrap();
                        writer.execute_raw(match change {
                            "release" => "INSERT INTO file_reservation_releases(reservation_id, released_ts) VALUES(401, 5000000)",
                            "renewal" => "UPDATE file_reservations SET expires_ts=expires_ts+1000000 WHERE id=401",
                            "revision" => "UPDATE file_reservations SET revision=revision+1 WHERE id=401",
                            "generation" => "UPDATE db_identity SET generation_id='ccdd' WHERE singleton=0",
                            _ => unreachable!(),
                        }).unwrap();
                        writer.execute_raw("COMMIT").unwrap();
                        mcp_agent_mail_db::close_db_conn(writer, "independent renewal race writer");
                    }));
                });
                let mut attempted = false;
                let result = repair_one(
                    cx,
                    pool,
                    config,
                    &source,
                    &mut attempted,
                    &stop,
                    &mut ReservationArchiveState::default(),
                    &CommittedDirectories::default(),
                );
                assert!(
                    result.is_err(),
                    "stale renewal published after {change}: {result:?}"
                );
                assert!(attempted, "the native renewal stage must have been reached");
                AFTER_RENEWAL_STAGE.with(|slot| assert!(slot.borrow().is_none()));
                assert_eq!(fs::read(path).unwrap(), expected, "{change}");
                assert_eq!(repo.head().unwrap().target().unwrap(), head, "{change}");
                assert!(
                    fs::read_dir(target(config).parent().unwrap())
                        .unwrap()
                        .all(|entry| !entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".tmp-")),
                    "a refused {change} must discard only its private stage"
                );
            });
        }
    }

    #[test]
    fn renewal_and_ordinary_terminal_writer_share_publication_ownership() {
        fixture(|cx, pool, config| {
            let source = seed_lost_renewal(cx, pool, config);
            let archive = crate::ensure_archive(config, &source.slug).unwrap();
            let mut terminal = source.artifact.clone();
            terminal["released_ts"] = json!("1970-01-01T00:00:05Z");
            let writer_archive = archive.clone();
            let writer_config = config.clone();
            let writer_record = terminal.clone();
            AFTER_RENEWAL_STAGE.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |_, path| {
                    let before = fs::read(path).unwrap();
                    let blocked = crate::write_file_reservation_record(
                        &writer_archive,
                        &writer_config,
                        &writer_record,
                    );
                    assert!(
                        matches!(blocked, Err(crate::StorageError::LockContention { .. })),
                        "{blocked:?}"
                    );
                    assert_eq!(fs::read(path).unwrap(), before);
                }));
            });
            assert_eq!(pass(cx, pool, config).repaired, 1);
            AFTER_RENEWAL_STAGE.with(|slot| assert!(slot.borrow().is_none()));
            // Once repair returns ownership, the real ordinary terminal writer
            // wins. Later recovery cannot resurrect the still-active DB row.
            crate::write_file_reservation_record(&archive, config, &terminal).unwrap();
            let published = fs::read(target(config)).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&published).unwrap(),
                terminal
            );
            let report = pass(cx, pool, config);
            assert_eq!(
                (report.attempted, report.repaired, report.deferred),
                (0, 0, 1)
            );
            assert_eq!(fs::read(target(config)).unwrap(), published);
        });
    }

    #[test]
    fn sparse_active_discovery_bounds_history_and_retains_unpublished_eligible_ids() {
        fixture(|cx, pool, config| {
            let future = mcp_agent_mail_db::now_micros() + 3_600_000_000;
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE file_reservations SET expires_ts=9000000 WHERE id=401")
                .unwrap();
            for id in 402..=610 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) SELECT {id}, project_id, agent_id, 'src/{id}.rs', \"exclusive\", reason, created_ts, expires_ts, NULL FROM file_reservations WHERE id=401")).unwrap();
            }
            conn.execute_raw(&format!(
                "UPDATE file_reservations SET expires_ts={future}, released_ts=5000000 WHERE id=500"
            ))
            .unwrap();
            conn.execute_raw(&format!(
                "UPDATE file_reservations SET expires_ts={future} WHERE id=501 OR id BETWEEN 600 AND 605"
            ))
            .unwrap();
            conn.execute_raw("INSERT INTO file_reservation_releases(reservation_id, released_ts) VALUES(501, 5000000)").unwrap();
            conn.execute_raw(&format!(
                "UPDATE file_reservations SET created_ts={future}, expires_ts={} WHERE id=502",
                future + 3_600_000_000,
            ))
            .unwrap();
            let before = conn
                .query_sync("SELECT id, created_ts, expires_ts, released_ts FROM file_reservations WHERE id <= 610 ORDER BY id", &[])
                .unwrap()
                .into_iter()
                .map(|row| (
                    row.get_named::<i64>("id").unwrap(),
                    row.get_named::<i64>("created_ts").unwrap(),
                    row.get_named::<i64>("expires_ts").unwrap(),
                    row.get_named::<Option<i64>>("released_ts").unwrap(),
                ))
                .collect::<Vec<_>>();
            drop(conn);
            let stop = AtomicBool::new(false);
            let mut cursor = ActiveReservationCursor::default();
            let first =
                reconcile_active_reservations(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((first.scanned, first.attempted, first.repaired), (0, 0, 0));
            assert_eq!(
                cursor.after, 528,
                "discovery must stop after 128 metadata rows"
            );
            assert_eq!(cursor.ceiling, Some(610));
            assert!(first.discovery_advanced && first.more);

            // New arrivals cannot expand the captured round. This lease must
            // remain untouched while the old sparse history catches up.
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) SELECT 900, project_id, agent_id, 'new.rs', \"exclusive\", reason, created_ts, expires_ts, NULL FROM file_reservations WHERE id=600").unwrap();
            drop(conn);
            let second =
                reconcile_active_reservations(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(
                (second.scanned, second.attempted, second.repaired),
                (4, 4, 4)
            );
            assert_eq!(
                cursor.after, 603,
                "a metadata page cannot consume an unpublished lease"
            );
            assert!(second.discovery_advanced && second.more);
            let third =
                reconcile_active_reservations(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((third.scanned, third.attempted, third.repaired), (2, 2, 2));
            assert_eq!(cursor.after, 610);
            assert!(cursor.ceiling.is_none());
            assert!(third.discovery_advanced && !third.more);
            for id in 600..=605 {
                assert_committed(cx, pool, config, id);
            }
            for id in [401, 500, 501, 502, 900] {
                assert!(
                    !config
                        .storage_root
                        .join(format!(
                            "projects/project/file_reservations/id-{id}-gaabb.json"
                        ))
                        .exists()
                );
            }
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let after = conn
                .query_sync("SELECT id, created_ts, expires_ts, released_ts FROM file_reservations WHERE id <= 610 ORDER BY id", &[])
                .unwrap()
                .into_iter()
                .map(|row| (
                    row.get_named::<i64>("id").unwrap(),
                    row.get_named::<i64>("created_ts").unwrap(),
                    row.get_named::<i64>("expires_ts").unwrap(),
                    row.get_named::<Option<i64>>("released_ts").unwrap(),
                ))
                .collect::<Vec<_>>();
            assert_eq!(
                after, before,
                "discovery and repair must not mutate source rows"
            );
        });
    }

    #[test]
    fn active_discovery_caps_candidates_without_consuming_the_metadata_page_tail() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..=440 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) SELECT {id}, project_id, agent_id, 'src/{id}.rs', \"exclusive\", reason, created_ts, expires_ts, NULL FROM file_reservations WHERE id=401")).unwrap();
            }
            drop(conn);
            let mut cursor = ActiveReservationCursor::default();
            let first = select_ids(cx, pool, config, &mut cursor).unwrap();
            assert_eq!(first.ids, (401..=432).collect::<Vec<_>>());
            assert_eq!(first.ineligible_prefix, 0);
            assert_eq!(first.examined_through, 432);
            assert!(first.more);
            assert_eq!(
                cursor.after, 0,
                "selection alone cannot consume eligible IDs"
            );
            cursor.after = first.examined_through;
            let rest = select_ids(cx, pool, config, &mut cursor).unwrap();
            assert_eq!(rest.ids, (433..=440).collect::<Vec<_>>());
            assert_eq!(rest.examined_through, 440);
            assert!(!rest.more);
        });
    }

    #[test]
    fn bounded_round_progresses_past_conflicts_and_defers_new_arrivals_to_next_round() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..411 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) SELECT {id}, project_id, agent_id, 'src/{id}.rs', \"exclusive\", reason, created_ts, expires_ts, NULL FROM file_reservations WHERE id=401")).unwrap();
            }
            drop(conn);
            let path = target(config);
            crate::ensure_parent_dir(&path).unwrap();
            fs::write(&path, b"malformed retained evidence").unwrap();
            let mut cursor = ActiveReservationCursor::default();
            let first = reconcile_active_reservations(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!((first.repaired, first.deferred), (WRITES_PER_PASS, 1));
            assert_eq!((first.deferred_transient, first.retry_len), (0, 0));
            assert!(first.more);
            let ceiling = cursor.ceiling;
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) SELECT 900, project_id, agent_id, 'new.rs', \"exclusive\", reason, created_ts, expires_ts, NULL FROM file_reservations WHERE id=401").unwrap();
            drop(conn);
            let second = reconcile_active_reservations(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(second.repaired, WRITES_PER_PASS);
            assert_eq!(cursor.ceiling, ceiling);
            assert!(cursor.after < 900);
            assert_eq!(fs::read(path).unwrap(), b"malformed retained evidence");
        });
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_destination_is_preserved_and_does_not_redirect_repair() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            crate::ensure_archive(config, &source.slug).unwrap();
            let path = target(config);
            crate::ensure_parent_dir(&path).unwrap();
            let outside = config.storage_root.join("outside.json");
            fs::write(&outside, b"outside evidence").unwrap();
            std::os::unix::fs::symlink(&outside, &path).unwrap();
            let report = pass(cx, pool, config);
            assert_eq!((report.repaired, report.deferred), (0, 1));
            assert_eq!(fs::read_link(&path).unwrap(), outside);
            assert_eq!(fs::read(outside).unwrap(), b"outside evidence");
        });
    }

    #[test]
    fn shutdown_and_foreign_mailbox_binding_do_not_authorize_writes() {
        fixture(|cx, pool, config| {
            let mut cursor = ActiveReservationCursor::default();
            let report = reconcile_active_reservations(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(true),
            )
            .unwrap();
            assert!(report.interrupted);
            assert_eq!(report.scanned, 0);
            assert!(!target(config).exists());
            let other = config.storage_root.join("other.sqlite3");
            fs::write(&other, b"not this mailbox").unwrap();
            let foreign = Config {
                database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&other),
                ..config.clone()
            };
            assert!(
                reconcile_active_reservations(
                    cx,
                    pool,
                    &foreign,
                    &mut cursor,
                    &AtomicBool::new(false)
                )
                .is_err()
            );
            assert!(!target(config).exists());
            assert_eq!(fs::read(other).unwrap(), b"not this mailbox");
        });
    }

    fn assert_committed(cx: &Cx, pool: &DbPool, config: &Config, id: i64) {
        let source = read_source(cx, pool, id).unwrap().unwrap();
        let relative = format!(
            "projects/{}/file_reservations/{}",
            source.slug,
            reservation_artifact_filename(Some(&source.generation), id),
        );
        let path = config.storage_root.join(&relative);
        let artifact = read_artifact(&path).unwrap().unwrap();
        assert_eq!(artifact.value, source.artifact);
        let repo = Repository::open(&config.storage_root).unwrap();
        let tree = head_tree(&repo).unwrap().unwrap();
        assert_eq!(
            committed_artifact(&repo, Some(&tree), &relative)
                .unwrap()
                .unwrap()
                .bytes,
            artifact.bytes,
        );
        assert_eq!(read_source(cx, pool, id).unwrap().unwrap(), source);
    }

    #[test]
    fn promotion_defers_active_repair_without_consuming_the_round() {
        use mcp_agent_mail_db::write_barrier::{
            DrainOutcome, acquire_promotion_barrier_draining, active_writer_count,
            begin_write_activity, try_acquire_promotion_barrier_if_idle,
        };
        for parent_writer in [false, true] {
            fixture(|cx, pool, config| {
                let source = read_source(cx, pool, 401).unwrap().unwrap();
                assert_eq!(active_writer_count(), 0);
                let parent = parent_writer.then(begin_write_activity);
                let (ready_tx, ready_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                let owner = std::thread::spawn(move || {
                    let gate = if parent_writer {
                        let (gate, outcome) = acquire_promotion_barrier_draining(Duration::ZERO);
                        assert!(matches!(
                            outcome,
                            DrainOutcome::TimedOut {
                                remaining_writers: 1
                            }
                        ));
                        gate
                    } else {
                        try_acquire_promotion_barrier_if_idle().expect("idle promotion")
                    };
                    ready_tx.send(()).unwrap();
                    let released = release_rx.recv_timeout(Duration::from_secs(10));
                    drop(gate);
                    released
                });
                ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let mut cursor = ActiveReservationCursor {
                    identity: "retained source".into(),
                    after: 17,
                    ceiling: Some(401),
                    ..Default::default()
                };
                let refused = reconcile_active_reservations(
                    cx,
                    pool,
                    config,
                    &mut cursor,
                    &AtomicBool::new(false),
                );
                let writers = active_writer_count();
                let initialized = config.storage_root.join("projects").exists();
                drop(parent);
                let _ = release_tx.send(());
                assert!(
                    owner.join().unwrap().is_ok(),
                    "repair waited for promotion expiry"
                );
                assert!(refused.unwrap_err().contains("admission contention"));
                assert_eq!(writers, usize::from(parent_writer));
                assert!(!initialized);
                assert_eq!(
                    (&*cursor.identity, cursor.after, cursor.ceiling),
                    ("retained source", 17, Some(401))
                );
                assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
                let resumed = reconcile_active_reservations(
                    cx,
                    pool,
                    config,
                    &mut cursor,
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!((resumed.repaired, resumed.deferred), (1, 0));
                assert_committed(cx, pool, config, 401);
                assert_eq!(active_writer_count(), 0);
            });
        }
    }

    #[test]
    fn busy_global_fence_does_not_initialize_an_archive_or_hold_database_admission() {
        use mcp_agent_mail_db::write_barrier::{
            active_writer_count, try_acquire_promotion_barrier_if_idle,
        };
        for existing_archive in [false, true] {
            fixture(|cx, pool, config| {
                if existing_archive {
                    crate::ensure_archive(config, "project").unwrap();
                }
                crate::flush_async_commits();
                let epoch_path = config
                    .storage_root
                    .join(".git")
                    .join(crate::ARCHIVE_EPOCH_FILE_NAME);
                let stamp = fs::read(&epoch_path).ok();
                let epoch = crate::archive_mutation_epoch();
                let source = read_source(cx, pool, 401).unwrap().unwrap();
                let (ready_tx, ready_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                let owner = std::thread::spawn(move || {
                    crate::with_archive_snapshot_publication_fence(|| {
                        ready_tx.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(10))
                    })
                });
                ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let mut cursor = ActiveReservationCursor::default();
                let first = reconcile_active_reservations(
                    cx,
                    pool,
                    config,
                    &mut cursor,
                    &AtomicBool::new(false),
                );
                let writers = active_writer_count();
                let gate = try_acquire_promotion_barrier_if_idle();
                let can_promote = gate.is_some();
                drop(gate);
                let observations = (
                    target(config).exists(),
                    config.storage_root.join(".git").exists(),
                    fs::read(&epoch_path).ok(),
                    crate::archive_mutation_epoch(),
                    crate::archive_mutations_active(),
                );
                let _ = release_tx.send(());
                assert!(
                    owner.join().unwrap().is_ok(),
                    "repair waited for fence-owner expiry"
                );
                let first = first.unwrap();
                assert_eq!(
                    (
                        first.scanned,
                        first.deferred,
                        first.repaired,
                        first.attempted
                    ),
                    (1, 1, 0, 0)
                );
                assert_eq!((first.deferred_transient, first.retry_len), (1, 1));
                assert!(first.more);
                assert_eq!(observations, (false, existing_archive, stamp, epoch, 0));
                assert_eq!(writers, 0);
                assert!(can_promote);
                assert!(
                    cursor.ceiling.is_none(),
                    "the finite discovery round must finish independently of retry debt"
                );
                assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                conn.execute_raw("UPDATE file_reservations SET reason='renewed while deferred', expires_ts=expires_ts+1000000 WHERE id=401").unwrap();
                drop(conn);
                let resumed = reconcile_active_reservations(
                    cx,
                    pool,
                    config,
                    &mut cursor,
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!((resumed.repaired, resumed.deferred), (1, 0));
                assert_eq!(resumed.retry_len, 0);
                assert_committed(cx, pool, config, 401);
                assert_eq!(
                    read_artifact(&target(config)).unwrap().unwrap().value["reason"],
                    "renewed while deferred"
                );
                assert_eq!(active_writer_count(), 0);
            });
        }
    }

    #[test]
    fn busy_project_does_not_strand_other_leases_or_resurrect_a_later_release() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(72, 'other', '/other', 1)").unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(82, 72, 'GreenStone', 'test', 'test', 1, 1)").unwrap();
            conn.execute_raw("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) SELECT 501, 72, 82, 'other.rs', 1, 'other lease', created_ts, expires_ts, NULL FROM file_reservations WHERE id=401").unwrap();
            drop(conn);
            let archive = crate::ensure_archive(config, "project").unwrap();
            crate::ensure_archive(config, "other").unwrap();
            crate::flush_async_commits();
            let process = crate::archive_process_lock(&archive).unwrap();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let owner = std::thread::spawn(move || {
                let _held = process.lock().unwrap();
                ready_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(10))
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut cursor = ActiveReservationCursor::default();
            let first = reconcile_active_reservations(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            );
            let missing = !target(config).exists();
            let other = config
                .storage_root
                .join("projects/other/file_reservations/id-501-gaabb.json");
            let other_present = other.exists();
            let _ = release_tx.send(());
            assert!(
                owner.join().unwrap().is_ok(),
                "repair waited for project-owner expiry"
            );
            let first = first.unwrap();
            assert_eq!((first.scanned, first.deferred, first.repaired), (2, 1, 1));
            assert_eq!((first.deferred_transient, first.retry_len), (1, 1));
            assert!(missing && other_present);
            assert_committed(cx, pool, config, 501);
            // Release the previously active row while its repair is deferred.
            // The retry must consult both release stores, never a payload
            // captured before contention. Keep the same cursor, without reset.
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO file_reservation_releases(reservation_id, released_ts) VALUES(401, 5000000)").unwrap();
            drop(conn);
            let resumed = reconcile_active_reservations(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(
                (resumed.repaired, resumed.unchanged, resumed.deferred),
                (0, 2, 0)
            );
            assert_eq!(
                resumed.retry_len, 0,
                "the released retry is settled, not replayed"
            );
            assert!(!target(config).exists());
            assert!(read_source(cx, pool, 401).unwrap().is_none());
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    #[test]
    fn shutdown_during_project_contention_retains_the_candidate_for_resume() {
        fixture(|cx, pool, config| {
            let archive = crate::ensure_archive(config, "project").unwrap();
            crate::flush_async_commits();
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let process = crate::archive_process_lock(&archive).unwrap();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let cancel = std::sync::Arc::clone(&stop);
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let owner = std::thread::spawn(move || {
                let _held = process.lock().unwrap();
                // Latch the real project-lock lookup after mutation admission.
                // Its window then stays observable until shutdown is requested,
                // even when a fenced repair only tries the busy project once.
                let lookup = crate::ARCHIVE_LOCK_MAP.get().unwrap().locks.write();
                ready_tx.send(()).unwrap();
                // Observe the actual repair mutation window, not a timed guess
                // about when the worker will reach the held project mutex.
                let deadline = Instant::now() + Duration::from_secs(5);
                while crate::archive_mutations_active() == 0 && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                let observed = crate::archive_mutations_active() > 0;
                cancel.store(true, Ordering::Release);
                drop(lookup);
                let released = release_rx.recv_timeout(Duration::from_secs(10));
                (observed, released)
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut cursor = ActiveReservationCursor::default();
            let interrupted = reconcile_active_reservations(cx, pool, config, &mut cursor, &stop);
            let absent = !target(config).exists();
            let _ = release_tx.send(());
            let (observed, released) = owner.join().unwrap();
            assert!(observed && released.is_ok());
            let interrupted = interrupted.unwrap();
            assert!(interrupted.interrupted && interrupted.more);
            assert_eq!(
                (interrupted.scanned, interrupted.attempted, cursor.after),
                (0, 0, 0)
            );
            assert!(absent);
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
            let resumed = reconcile_active_reservations(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!((resumed.repaired, resumed.deferred), (1, 0));
            assert_committed(cx, pool, config, 401);
        });
    }

    #[test]
    fn contended_active_lease_is_retried_before_the_discovery_round_finishes() {
        fixture(|cx, pool, config| {
            let original = read_source(cx, pool, 401).unwrap().unwrap();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..=480 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) SELECT {id}, project_id, agent_id, 'src/{id}.rs', \"exclusive\", reason, created_ts, expires_ts, NULL FROM file_reservations WHERE id=401")).unwrap();
            }
            drop(conn);
            crate::ensure_archive(config, "project").unwrap();
            crate::flush_async_commits();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let owner = std::thread::spawn(move || {
                crate::with_archive_snapshot_publication_fence(|| {
                    ready_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(10))
                })
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut cursor = ActiveReservationCursor::default();
            let refused = reconcile_active_reservations(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            );
            let before = (cursor.after, cursor.ceiling, target(config).exists());
            let _ = release_tx.send(());
            assert!(
                owner.join().unwrap().is_ok(),
                "repair must not wait for the fence"
            );
            let refused = refused.unwrap();
            assert_eq!(
                (refused.scanned, refused.attempted, refused.repaired),
                (32, 0, 0)
            );
            assert_eq!((refused.deferred_transient, refused.retry_len), (32, 32));
            assert_eq!(before, (432, Some(480), false));

            let resumed = reconcile_active_reservations(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(resumed.repaired, WRITES_PER_PASS);
            assert_eq!(resumed.deferred, 0);
            assert!(resumed.scanned <= 32 && resumed.attempted <= WRITES_PER_PASS);
            assert_eq!(
                resumed.retry_len, 30,
                "two retry and two discovery repairs share the budget"
            );
            assert_eq!(cursor.ceiling, Some(480));
            assert!(
                cursor.after > 432 && cursor.after < 480,
                "discovery must also progress"
            );
            assert_committed(cx, pool, config, 401);
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), original);
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    #[test]
    fn source_rebinding_discards_old_retry_debt_before_reading_new_ids() {
        fixture(|cx, pool, config| {
            let mut cursor = ActiveReservationCursor {
                identity: "retired mailbox generation".into(),
                after: 9_000,
                ceiling: Some(10_000),
                retry_first: true,
                ..Default::default()
            };
            assert!(cursor.retries.defer(9_001, Instant::now()));
            let report = reconcile_active_reservations(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(
                (report.scanned, report.repaired, report.deferred),
                (1, 1, 0)
            );
            assert_eq!(report.retry_len, 0);
            assert_eq!(cursor.identity, pool.sqlite_identity_key());
            assert_committed(cx, pool, config, 401);
        });
    }

    #[test]
    fn retry_classification_does_not_turn_conflicts_or_permissions_into_contention() {
        #[cfg(any(unix, windows))]
        for error in crate::recovery::descriptor_exhaustion_errors() {
            assert!(RepairFailure::from(crate::StorageError::Io(error)).transient);
        }
        for kind in [
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::AlreadyExists,
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::ResourceBusy,
            std::io::ErrorKind::StorageFull,
            std::io::ErrorKind::QuotaExceeded,
            std::io::ErrorKind::OutOfMemory,
        ] {
            let failure =
                RepairFailure::from(crate::StorageError::Io(std::io::Error::new(kind, "test")));
            assert!(failure.transient, "{kind:?}");
        }
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::InvalidData,
            std::io::ErrorKind::InvalidInput,
            std::io::ErrorKind::NotFound,
        ] {
            let failure = RepairFailure::from(crate::StorageError::Io(std::io::Error::new(
                kind,
                "storage full or database locked is only text",
            )));
            assert!(!failure.transient, "{kind:?}");
        }
        assert!(!RepairFailure::from(invalid("terminal evidence must be preserved")).transient);
        assert!(!RepairFailure::from("malformed source identity").transient);
        assert!(
            RepairFailure::from(crate::StorageError::LockContention {
                message: "publication fence busy".to_string(),
            })
            .transient
        );
    }

    #[cfg(unix)]
    #[test]
    fn active_progress_preserves_legacy_staging_symlink_and_foreign_bytes() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let sentinel = elsewhere.path().join("operator-data");
        fs::write(&sentinel, b"keep operator data intact").unwrap();
        let doctor = root.path().join("doctor");
        fs::create_dir(&doctor).unwrap();
        let legacy_stage = doctor.join(format!(".{PROGRESS_FILE}.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&sentinel, &legacy_stage).unwrap();
        let progress = ActiveReservationProgress {
            pid: 1,
            pass_us: 100,
            last_repair_us: Some(90),
        };

        record_progress(root.path(), &progress).unwrap();

        assert_eq!(fs::read(&sentinel).unwrap(), b"keep operator data intact");
        assert_eq!(fs::read_link(&legacy_stage).unwrap(), sentinel);
        assert!(
            fs::symlink_metadata(progress_path(root.path()))
                .unwrap()
                .is_file()
        );
        assert_eq!(read_progress(root.path()), Some(progress));
    }

    #[test]
    fn active_progress_defers_locked_merge_and_preserves_other_owner_repair() {
        let root = tempfile::tempdir().unwrap();
        let repaired = ActiveReservationProgress {
            pid: 1,
            pass_us: 100,
            last_repair_us: Some(90),
        };
        record_progress(root.path(), &repaired).unwrap();
        let before = fs::read(progress_path(root.path())).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(progress_path(root.path()).with_extension("json.lock"))
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).unwrap();
        let idle = ActiveReservationProgress {
            pid: 2,
            pass_us: 200,
            last_repair_us: None,
        };

        let error = record_progress(root.path(), &idle).expect_err("another owner holds the merge");
        assert_eq!(
            error.raw_os_error(),
            fs2::lock_contended_error().raw_os_error()
        );
        assert_eq!(fs::read(progress_path(root.path())).unwrap(), before);
        assert_eq!(read_progress(root.path()), Some(repaired));
        drop(lock);

        record_progress(root.path(), &idle).unwrap();
        assert_eq!(
            read_progress(root.path()),
            Some(ActiveReservationProgress {
                last_repair_us: Some(90),
                ..idle
            })
        );
    }

    #[test]
    fn active_progress_round_trips_and_keeps_the_latest_repair_across_owners() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(read_progress(root.path()), None);
        let repaired = ActiveReservationProgress {
            pid: 1,
            pass_us: 100,
            last_repair_us: Some(90),
        };
        record_progress(root.path(), &repaired).unwrap();
        assert_eq!(read_progress(root.path()), Some(repaired));

        let idle_other_owner = ActiveReservationProgress {
            pid: 2,
            pass_us: 200,
            last_repair_us: None,
        };
        record_progress(root.path(), &idle_other_owner).unwrap();
        assert_eq!(
            read_progress(root.path()),
            Some(ActiveReservationProgress {
                pid: 2,
                pass_us: 200,
                last_repair_us: Some(90),
            })
        );

        let stepped_back_clock = ActiveReservationProgress {
            pid: 3,
            pass_us: 10,
            last_repair_us: None,
        };
        record_progress(root.path(), &stepped_back_clock).unwrap();
        assert_eq!(
            read_progress(root.path()),
            Some(ActiveReservationProgress {
                pid: 3,
                pass_us: 10,
                last_repair_us: Some(90),
            })
        );

        let far_future = ActiveReservationProgress {
            pid: 4,
            pass_us: 10 + PROGRESS_CLOCK_SKEW_US + 1_000,
            last_repair_us: Some(10 + PROGRESS_CLOCK_SKEW_US + 1_000),
        };
        record_progress(root.path(), &far_future).unwrap();
        record_progress(root.path(), &stepped_back_clock).unwrap();
        assert_eq!(read_progress(root.path()), Some(stepped_back_clock));
    }
}
