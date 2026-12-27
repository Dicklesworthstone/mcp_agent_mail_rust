//! Bounded repair of terminal reservation releases from the live mailbox.
//!
//! A lost release artifact must not require another client to visit the project
//! before its pre-commit guard stops honoring the old holder. This pass only
//! publishes terminal releases: it never recreates an ACTIVE lease, changes a
//! DB row, or replaces another generation's reservation history.

use std::fs;
use std::io::Read as _;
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
use sha1::{Digest as _, Sha1};

use super::agent_reconcile::{
    Artifact, committed_artifact, committed_artifact_in, head_tree, read_artifact,
};
use super::{CommittedDirectories, ReservationArchiveState, reservation_artifact_state};
use crate::{ProjectArchive, StorageError};

mod durability;
mod repair_lock;
mod retry;

pub(in crate::recovery) use self::retry::HistoryPace;

const IDS_PER_BATCH: i64 = 32;
const MAX_REPAIRS_PER_BATCH: usize = 4;
const PRIORITY_IDS_PER_BATCH: i64 = 16;
const PRIORITY_REPAIRS_PER_BATCH: usize = 2;
const MAX_SOURCE_BYTES: i64 = 32 * 1024;
const MAX_ARTIFACT_BYTES: usize = 128 * 1024;

/// Default-on for live file-backed mailboxes; invalid overrides fail disabled.
#[must_use]
pub fn enabled(config: &Config) -> bool {
    mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(&config.database_url).is_some()
        && mcp_agent_mail_core::config::process_env_value(
            "AM_RESERVATION_ARCHIVE_RECONCILE_ENABLED",
        )
        .is_none_or(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

/// Finite rounds revisit old releases even while new reservations arrive.
/// Transient archive failures retain bounded retry debt until they are checked
/// again against the live source, rather than waiting for either round to wrap.
#[derive(Debug, Default)]
pub struct ReservationReconcileCursor {
    source_identity: String,
    priority: ScanPosition,
    history: ScanPosition,
    retries: retry::RetryQueue,
    pace: HistoryPace,
}

impl ReservationReconcileCursor {
    /// Earliest retained retry, not permission to reuse an earlier source read.
    #[must_use]
    pub fn next_retry_at(&self) -> Option<Instant> {
        self.retries.next_ready_at()
    }

    #[must_use]
    pub fn has_retry_capacity(&self) -> bool {
        !self.retries.is_full()
    }
}

#[derive(Debug, Default)]
struct ScanPosition {
    after: i64,
    ceiling: Option<i64>,
}

/// Counts cover this pass only; deferred evidence remains visible to doctor.
#[derive(Debug, Default, Serialize)]
pub struct ReservationReconcileReport {
    pub scanned: usize,
    pub unchanged: usize,
    /// Subset of `unchanged` verified as current terminal releases under
    /// the publication fence. Active and missing rows do not enter the fence.
    pub verified_releases: usize,
    /// Publication attempts, including writes followed by a failed Git commit.
    pub attempted: usize,
    pub repaired: usize,
    pub deferred: usize,
    /// Lock or temporary I/O failures retained for source-revalidated retry.
    pub deferred_transient: usize,
    /// Pending IDs, including those whose per-ID cooldown has not elapsed.
    pub retry_len: usize,
    /// Shared publication admission blocked the entire lane. A busy follow-up
    /// probe can set this without scanning or deferring another reservation.
    pub publication_fence_busy: bool,
    pub scan_advanced: bool,
    pub interrupted: bool,
    pub budget_exhausted: bool,
}

const PROGRESS_FILE: &str = "reservation-reconcile.json";
const MAX_PROGRESS_BYTES: u64 = 4096;
/// How far in the future a recorded progress time may lie and still count:
/// beyond it the clock moved backwards, and a future time must not read as
/// recent progress (or survive the max-merge) indefinitely.
pub const PROGRESS_CLOCK_SKEW_US: i64 = 60 * 1_000_000;

/// What `am doctor health` needs to tell a converging reconciler from a stuck
/// or absent one: when the last pass completed and when one last republished
/// a release. The mailbox owner records it after every pass (br-kp1in.19).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservationReconcileProgress {
    pub pid: u32,
    /// Completion of the last pass, microseconds since the epoch.
    pub pass_us: i64,
    /// The last pass, by any owner of this mailbox, that republished at least
    /// one release.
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
    progress: &ReservationReconcileProgress,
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
pub fn read_progress(storage_root: &Path) -> Option<ReservationReconcileProgress> {
    let bytes = mcp_agent_mail_core::disk::read_regular_file_no_follow_bounded(
        &progress_path(storage_root),
        MAX_PROGRESS_BYTES,
    )
    .ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Debug, PartialEq)]
struct ReleaseSource {
    id: i64,
    project_id: i64,
    agent_id: i64,
    project_slug: String,
    generation: Option<String>,
    artifact: Value,
}

/// An unavailable source is not evidence that a terminal release conflicts.
/// Keep that distinction through the publication lock's storage-error boundary
/// so the scheduler retains only the ID and rereads the source on its next try.
#[derive(Debug, thiserror::Error)]
#[error("{detail}")]
struct ReleaseFailure {
    detail: String,
    transient: bool,
    publication_fence_busy: bool,
}

impl ReleaseFailure {
    fn publication_admission(error: StorageError) -> Self {
        // Only contention at this boundary is shared across all projects.
        // Project locks can return the same error variant after admission.
        Self {
            publication_fence_busy: matches!(error, StorageError::LockContention { .. }),
            ..Self::from(error)
        }
    }

    fn source_unavailable(error: impl std::fmt::Display) -> Self {
        Self {
            detail: source_error(error),
            transient: true,
            publication_fence_busy: false,
        }
    }
}

impl From<String> for ReleaseFailure {
    fn from(detail: String) -> Self {
        Self {
            detail,
            transient: false,
            publication_fence_busy: false,
        }
    }
}

impl From<&str> for ReleaseFailure {
    fn from(detail: &str) -> Self {
        detail.to_string().into()
    }
}

impl From<StorageError> for ReleaseFailure {
    fn from(error: StorageError) -> Self {
        Self {
            transient: retry::transient(&error),
            detail: error.to_string(),
            publication_fence_busy: false,
        }
    }
}

impl From<std::io::Error> for ReleaseFailure {
    fn from(error: std::io::Error) -> Self {
        StorageError::Io(error).into()
    }
}

fn invalid(message: impl Into<String>) -> StorageError {
    StorageError::InvalidPath(message.into())
}

fn source_error(error: impl std::fmt::Display) -> String {
    let error = DbError::Sqlite(error.to_string());
    corruption_circuit_breaker().observe_error(&error);
    format!("reservation reconciliation source query failed: {error}")
}

fn outcome<T, E: std::fmt::Display>(value: Outcome<T, E>) -> Result<T, String> {
    match value {
        Outcome::Ok(value) => Ok(value),
        Outcome::Err(error) => Err(source_error(error)),
        Outcome::Cancelled(_) => Err("reservation reconciliation cancelled".into()),
        Outcome::Panicked(_) => Err("reservation reconciliation source read panicked".into()),
    }
}

fn timestamp(value: &Value) -> Option<i64> {
    match value {
        Value::Number(value) => value.as_i64(),
        Value::String(value) => value
            .trim()
            .parse()
            .ok()
            .or_else(|| mcp_agent_mail_core::iso_to_micros(value.trim())),
        _ => None,
    }
}

fn validate_source(pool: &DbPool, config: &Config) -> Result<(), String> {
    let selected =
        mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(&config.database_url)
            .ok_or("reservation reconciliation requires a file-backed source")?;
    if fs::canonicalize(selected).map_err(|error| error.to_string())?
        != fs::canonicalize(pool.sqlite_path()).map_err(|error| error.to_string())?
        || pool.search_identity_path() != pool.sqlite_path()
    {
        return Err("reservation reconciliation requires the configured live database".into());
    }
    if fs::canonicalize(pool.storage_root()).map_err(|error| error.to_string())?
        != fs::canonicalize(&config.storage_root).map_err(|error| error.to_string())?
    {
        return Err("reservation reconciliation pool and archive roots differ".into());
    }
    Ok(())
}

/// Admission, checkpoint binding and discovery all gate release retries. A
/// failed reader at any of those gates must leave the pool before the next
/// pass; successful reads of conflicting metadata remain ordinary refusals.
/// Keep this boundary around source reads only, never checkpoint or archive I/O.
fn read_discovery<T>(
    cx: &Cx,
    pool: &DbPool,
    read: impl FnOnce(&DbConn) -> Result<T, ReleaseFailure>,
) -> Result<T, String> {
    let conn = outcome(block_on(pool.acquire(cx)))?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(&conn)))
        .unwrap_or_else(|_| {
            Err(ReleaseFailure::source_unavailable(
                "reservation archive discovery read panicked",
            ))
        });
    if result.as_ref().is_err_and(|error| error.transient) {
        mcp_agent_mail_db::close_db_conn(conn.detach(), "failed reservation discovery read");
    }
    result.map_err(|error| error.detail)
}

fn discovery_query(
    conn: &DbConn,
    sql: &str,
    params: &[mcp_agent_mail_db::sqlmodel_core::Value],
) -> Result<Vec<mcp_agent_mail_db::sqlmodel_core::Row>, ReleaseFailure> {
    #[cfg(test)]
    tests::discovery_read_fault(conn)?;
    conn.query_sync(sql, params)
        .map_err(ReleaseFailure::source_unavailable)
}

fn require_writable(conn: &DbConn) -> Result<(), ReleaseFailure> {
    let mode = discovery_query(conn, "PRAGMA query_only", &[])?;
    if mode.first().and_then(|row| row.get_as::<i64>(0).ok()) != Some(0) {
        return Err("query-only snapshots cannot authorize reservation archive repair".into());
    }
    Ok(())
}

fn select_ids(
    cx: &Cx,
    pool: &DbPool,
    cursor: &mut ScanPosition,
    limit: i64,
    unexpired_only: bool,
) -> Result<Vec<i64>, String> {
    // Do not consume a new round until every query and ID decode succeeds.
    // The retry queue and its independent checkpoint owner are never copied.
    let mut selected = ScanPosition {
        after: cursor.after,
        ceiling: cursor.ceiling,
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
        // History walks a bounded primary-key window, including active rows as
        // unchanged, so a sparse release history cannot force a full table scan.
        // The window and the limit stand in the text as numbers: beside other
        // conditions the engine walks to a bound row number from the first row.
        let rows = discovery_query(
            conn,
            &format!(
                "SELECT fr.id FROM file_reservations fr WHERE fr.id > {} AND fr.id <= {} \
                 AND (? = 0 OR (fr.expires_ts > ? AND (fr.released_ts IS NOT NULL OR EXISTS \
                 (SELECT 1 FROM file_reservation_releases rr WHERE rr.reservation_id = fr.id)))) \
                 ORDER BY fr.id LIMIT {limit}",
                selected.after,
                selected.ceiling.unwrap_or(0),
            ),
            &[
                i64::from(unexpired_only).into(),
                pool.mailbox_now_micros().map_err(source_error)?.into(),
            ],
        )?;
        if rows.is_empty() {
            selected.ceiling = None;
        }
        Ok(rows
            .iter()
            .map(|row| row.get_named("id").map_err(source_error))
            .collect::<Result<Vec<_>, _>>()?)
    })?;
    *cursor = selected;
    Ok(ids)
}

fn read_source(cx: &Cx, pool: &DbPool, id: i64) -> Result<Option<ReleaseSource>, ReleaseFailure> {
    let conn = outcome(block_on(pool.acquire(cx))).map_err(ReleaseFailure::source_unavailable)?;
    let result = read_source_connection(&conn, id);
    if result.as_ref().is_err_and(|error| error.transient) {
        // Retrying on the maintenance pool's single failed reader can pin a
        // release forever. Detach only SQL failures; valid conflicting data
        // must neither churn the pool nor become publication authority.
        mcp_agent_mail_db::close_db_conn(conn.detach(), "failed reservation release source read");
    }
    result
}

fn read_source_connection(conn: &DbConn, id: i64) -> Result<Option<ReleaseSource>, ReleaseFailure> {
    // Include the two pre-publication rechecks, not archive writes or Git.
    // Their existing transient-error paths retire the uncertain connection
    // after releasing publication locks and retain this ID for a fresh read.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(test)]
        tests::source_read_panic(conn, id, false);
        let result = read_source_connection_inner(conn, id);
        #[cfg(test)]
        tests::source_read_panic(conn, id, true);
        result
    }))
    .unwrap_or_else(|_| {
        // The payload may contain private paths or reasons. It cannot become
        // an error detail, source projection, or permission to publish.
        Err(ReleaseFailure::source_unavailable(
            "reservation archive source read panicked",
        ))
    })
}

fn read_source_connection_inner(
    conn: &DbConn,
    id: i64,
) -> Result<Option<ReleaseSource>, ReleaseFailure> {
    // Identity, effective release and generation belong to one SQL snapshot.
    // Bound raw strings before materializing them; never seed a generation.
    let rows = super::query_reservation_source(conn, id, MAX_SOURCE_BYTES)
        .map_err(ReleaseFailure::source_unavailable)?;
    let [row] = rows.as_slice() else {
        return Err(
            "reservation source missing, oversized, or lacking project/holder authority".into(),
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
    let release = ledger.or_else(|| hot.and_then(|value| timestamp(&Value::String(value))));
    let Some(release) = release.filter(|value| *value > 0) else {
        return Ok(None);
    };
    let generation = row
        .get_named::<Option<String>>("generation_id")
        .map_err(source_error)?;
    if generation.as_ref().is_some_and(|value| {
        value.is_empty() || value.len() > 128 || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return Err("reservation database generation is invalid".into());
    }
    let slug = text("slug")?;
    let name = text("name")?;
    crate::validate_archive_component("project slug", &slug).map_err(|error| error.to_string())?;
    crate::validate_archive_component("agent name", &name).map_err(|error| error.to_string())?;
    let key = text("human_key")?;
    let pattern = text("path_pattern")?;
    let created = integer("created_ts")?;
    let expires = integer("expires_ts")?;
    let exclusive = integer("exclusive")?;
    let revision = integer("revision")?;
    if id <= 0
        || integer("id")? != id
        || !Path::new(&key).is_absolute()
        || pattern.trim().is_empty()
        || !matches!(exclusive, 0 | 1)
        || revision < 0
        || [created, expires, release]
            .into_iter()
            .any(|value| chrono::DateTime::from_timestamp_micros(value).is_none())
    {
        return Err("reservation source identity or timestamps are invalid".into());
    }
    let mut artifact = json!({
        "id": id, "project": key, "agent": name, "path_pattern": pattern.trim(),
        "exclusive": exclusive != 0, "reason": text("reason")?, "revision": revision,
        "created_ts": mcp_agent_mail_db::micros_to_iso(created),
        "expires_ts": mcp_agent_mail_db::micros_to_iso(expires),
        "released_ts": mcp_agent_mail_db::micros_to_iso(release),
    });
    if let Some(generation) = &generation {
        artifact["db_generation"] = json!(generation);
    }
    Ok(Some(ReleaseSource {
        id,
        project_id: integer("project_id")?,
        agent_id: integer("agent_id")?,
        project_slug: slug,
        generation,
        artifact,
    }))
}

fn validate_artifact(source: &ReleaseSource, value: &Value) -> crate::Result<()> {
    let source_revision = crate::reservation_publication_revision(source.id, &source.artifact)?;
    let artifact_revision = crate::reservation_publication_revision(source.id, value)?;
    let generation = match value.get("db_generation") {
        None => None,
        Some(Value::String(generation))
            if !generation.is_empty()
                && generation.len() <= 128
                && generation.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            Some(generation.as_str())
        }
        Some(_) => {
            return Err(invalid(
                "reservation generation metadata is malformed; preserved",
            ));
        }
    };
    if generation.is_some_and(|generation| Some(generation) != source.generation.as_deref()) {
        return Err(invalid(
            "reservation artifact belongs to a foreign generation; preserved",
        ));
    }
    for field in ["id", "project", "agent", "path_pattern"] {
        if value.get(field) != source.artifact.get(field) {
            return Err(invalid(format!(
                "reservation {field} conflicts with live identity; preserved"
            )));
        }
    }
    if value["exclusive"].as_bool().is_none()
        || (source_revision == artifact_revision
            && value["exclusive"] != source.artifact["exclusive"])
    {
        return Err(invalid(
            "reservation exclusive intent conflicts without a newer revision; preserved",
        ));
    }
    if source_revision > 0
        && source_revision == artifact_revision
        && (value["reason"] != source.artifact["reason"]
            || timestamp(&value["expires_ts"]) != timestamp(&source.artifact["expires_ts"]))
    {
        return Err(invalid(
            "equal reservation revision has conflicting intent or expiry; preserved",
        ));
    }
    if timestamp(&value["created_ts"]) != timestamp(&source.artifact["created_ts"]) {
        return Err(invalid(
            "reservation creation identity conflicts; preserved",
        ));
    }
    let release = &value["released_ts"];
    let absent = release.is_null()
        || release.as_f64() == Some(0.0)
        || release.as_str().is_some_and(|text| {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "" | "0" | "null" | "none"
            )
        });
    if !absent && timestamp(release).is_none() {
        return Err(invalid(
            "reservation release metadata is malformed; preserved",
        ));
    }
    // A different surviving terminal timestamp is evidence for manual review.
    // The automatic pass only fills a missing release, never moves one later.
    if !absent && timestamp(release) != timestamp(&source.artifact["released_ts"]) {
        return Err(invalid("reservation terminal release conflicts; preserved"));
    }
    Ok(())
}

struct Target {
    path: PathBuf,
    relative: String,
    working: Option<Artifact>,
    bytes: Vec<u8>,
    committed_matches: bool,
}

enum PreparedTarget {
    AbsentAlias,
    PreservedAlias,
    Ready(Target),
}

struct PreparedReleaseTargets {
    targets: Vec<Target>,
    preserved_alias: bool,
}

#[allow(clippy::too_many_arguments)]
fn prepare_target(
    archive: &ProjectArchive,
    repo: &Repository,
    tree: Option<&git2::Tree<'_>>,
    source: &ReleaseSource,
    path: PathBuf,
    optional: bool,
    archive_state: &mut ReservationArchiveState,
    verification: &PassVerification,
) -> crate::Result<PreparedTarget> {
    let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path)?;
    let working = read_artifact(&path)?;
    if !optional {
        archive_state.working = reservation_artifact_state(working.as_ref().map(|a| &a.value));
    }
    let committed = verification.committed(repo, tree, &relative)?;
    if !optional {
        archive_state.committed = reservation_artifact_state(committed.as_ref().map(|a| &a.value));
    }
    if optional && working.is_none() && committed.is_none() {
        return Ok(PreparedTarget::AbsentAlias);
    }
    let belongs = |artifact: &Artifact| {
        artifact.value["id"] == source.artifact["id"]
            && artifact
                .value
                .get("db_generation")
                .and_then(Value::as_str)
                .is_none_or(|generation| Some(generation) == source.generation.as_deref())
    };
    if optional
        && working
            .as_ref()
            .or(committed.as_ref())
            .is_some_and(|artifact| !belongs(artifact))
    {
        return Ok(PreparedTarget::PreservedAlias);
    }
    // The digest is reused by later leases. Its working copy, when present,
    // decides current ownership; a previous lease's committed digest remains
    // history and is not merged into this lease's release record.
    let committed = committed.filter(|artifact| !optional || belongs(artifact));
    for artifact in [working.as_ref(), committed.as_ref()].into_iter().flatten() {
        validate_artifact(source, &artifact.value)?;
    }
    let mut value = committed
        .as_ref()
        .map_or_else(|| json!({}), |artifact| artifact.value.clone());
    let object = value.as_object_mut().expect("validated metadata object");
    if let Some(working) = &working {
        object.extend(
            working
                .value
                .as_object()
                .expect("validated metadata object")
                .clone(),
        );
    }
    // A release is terminal even if a surviving artifact contains a newer
    // intent revision. Retain that revision's complete mutable snapshot while
    // taking the terminal marker and immutable identity from the live source.
    let mut latest = &source.artifact;
    let mut latest_revision = crate::reservation_publication_revision(source.id, latest)?;
    for artifact in [committed.as_ref(), working.as_ref()].into_iter().flatten() {
        let revision = crate::reservation_publication_revision(source.id, &artifact.value)?;
        if revision == latest_revision && revision > 0 {
            if artifact.value["exclusive"] != latest["exclusive"]
                || artifact.value["reason"] != latest["reason"]
                || timestamp(&artifact.value["expires_ts"]) != timestamp(&latest["expires_ts"])
            {
                return Err(invalid(
                    "equal reservation revision has conflicting intent or expiry; preserved",
                ));
            }
        } else if revision > latest_revision {
            if artifact.value["reason"].as_str().is_none()
                || timestamp(&artifact.value["expires_ts"]).is_none()
            {
                return Err(invalid(
                    "newer reservation revision has malformed intent or expiry; preserved",
                ));
            }
            latest = &artifact.value;
            latest_revision = revision;
        }
    }
    // Preserve unknown fields while restoring the DB-authored release record.
    object.extend(source.artifact.as_object().expect("source object").clone());
    if latest_revision > crate::reservation_publication_revision(source.id, &source.artifact)? {
        for field in ["revision", "exclusive", "reason", "expires_ts"] {
            object.insert(field.to_owned(), latest[field].clone());
        }
    }
    let bytes = serde_json::to_vec_pretty(&value)?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(invalid("reservation artifact exceeds byte bound"));
    }
    let committed_matches = committed
        .as_ref()
        .is_some_and(|artifact| artifact.bytes == bytes);
    Ok(PreparedTarget::Ready(Target {
        path,
        relative,
        working,
        bytes,
        committed_matches,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReleaseTargets {
    StableOnly,
    WithOwnedAliases,
}

/// Publication and durability confirmation share the same ownership rules.
/// A missing alias has no blocker in either copy. A reused alias is preserved,
/// but cannot discharge the failed release without separate ownership proof.
fn prepare_release_targets(
    archive: &ProjectArchive,
    repo: &Repository,
    tree: Option<&git2::Tree<'_>>,
    original: &ReleaseSource,
    selection: ReleaseTargets,
    archive_state: &mut ReservationArchiveState,
    verification: &mut PassVerification,
) -> crate::Result<PreparedReleaseTargets> {
    let root = crate::archive_project_root_checked(archive)?;
    let project_path = root.join("project.json");
    let project_rel = crate::rel_path_cached(&archive.canonical_repo_root, &project_path)?;
    verification.verify_project(repo, tree, &project_path, &project_rel, original)?;
    let dir = root.join("file_reservations");
    let stable = dir.join(reservation_artifact_filename(
        original.generation.as_deref(),
        original.id,
    ));
    let mut paths = vec![(stable, false)];
    if selection == ReleaseTargets::WithOwnedAliases {
        let digest = hex::encode(Sha1::digest(
            original.artifact["path_pattern"]
                .as_str()
                .expect("source path")
                .as_bytes(),
        ));
        paths.push((dir.join(format!("{digest}.json")), true));
        // Only the history reconciler visits reusable aliases, checking
        // their current owner. A closeout replay never writes these paths.
        if original.generation.is_some() {
            paths.push((dir.join(format!("id-{}.json", original.id)), true));
        }
    }
    let mut targets = Vec::new();
    let mut preserved_alias = false;
    for (path, optional) in paths {
        match prepare_target(
            archive,
            repo,
            tree,
            original,
            path,
            optional,
            archive_state,
            verification,
        )? {
            PreparedTarget::Ready(target) => targets.push(target),
            PreparedTarget::AbsentAlias => {}
            PreparedTarget::PreservedAlias => preserved_alias = true,
        }
    }
    Ok(PreparedReleaseTargets {
        targets,
        preserved_alias,
    })
}

enum ReleaseAdmission<'a> {
    Immediate,
    RetainedRetry(&'a AtomicBool),
}

/// Discovery and decoded project identity belong to one bounded batch, never
/// to the scan cursor. Neither cached value authorizes an artifact write: the
/// source, paths, HEAD, project bytes and target bytes are observed again under
/// the ordinary publication locks for every reservation.
#[derive(Default)]
struct PassVerification {
    reuse: bool,
    #[cfg(unix)]
    repository: Option<PassRepository>,
    project: Option<VerifiedProject>,
    directories: CommittedDirectories,
    #[cfg(test)]
    discoveries: usize,
    #[cfg(test)]
    project_decodes: usize,
}

struct VerifiedProject {
    path: PathBuf,
    slug: String,
    human_key: Value,
    working: Option<Vec<u8>>,
    committed: Option<Vec<u8>>,
}

/// Pin directory identities rather than trusting names, mtimes or sizes. The
/// open handles also prevent inode reuse from making a replaced repository
/// look like the repository discovered earlier in this batch.
#[cfg(unix)]
struct PassRepository {
    repository: Repository,
    root: fs::File,
    git_dir: fs::File,
    owner_uid: u32,
    config: Vec<u8>,
    packed_refs: Option<Vec<u8>>,
}

#[cfg(unix)]
impl PassRepository {
    fn pin_directory(path: &Path) -> std::io::Result<fs::File> {
        use std::os::unix::fs::OpenOptionsExt as _;

        fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
            .open(path)
    }

    fn same_directory(file: &fs::File, path: &Path, owner_uid: u32) -> bool {
        use std::os::unix::fs::MetadataExt as _;

        let Ok(current) = fs::symlink_metadata(path) else {
            return false;
        };
        let Ok(pinned) = file.metadata() else {
            return false;
        };
        current.is_dir()
            && current.dev() == pinned.dev()
            && current.ino() == pinned.ino()
            && current.uid() == owner_uid
            && pinned.uid() == owner_uid
    }

    fn capture(repository: Repository, root: &Path) -> Result<Self, Repository> {
        use std::os::unix::fs::MetadataExt as _;

        // Worktrees, gitfiles, unusual extensions and external configuration
        // includes keep the existing fresh-open path. Only the ordinary local
        // archive layout has a small, complete discovery witness here.
        let git_dir = root.join(".git");
        let capture = || {
            if repository.is_bare()
                || repository.path() != git_dir
                || repository.commondir() != git_dir
                || repository.workdir() != Some(root)
                || git_dir.join("objects").to_str().is_none()
                || fs::symlink_metadata(git_dir.join("commondir")).is_ok()
            {
                return None;
            }
            let pinned_root = Self::pin_directory(root).ok()?;
            let pinned_git_dir = Self::pin_directory(&git_dir).ok()?;
            let owner_uid = nix::unistd::geteuid().as_raw();
            // Only intrinsic current-user ownership can be reused. Archives
            // admitted through sudo/admin rules or safe.directory keep normal
            // discovery, including its live ownership/configuration check.
            if pinned_root.metadata().ok()?.uid() != owner_uid
                || pinned_git_dir.metadata().ok()?.uid() != owner_uid
            {
                return None;
            }
            let config = read_bounded_regular_bytes(&git_dir.join("config")).ok()??;
            let text = std::str::from_utf8(&config).ok()?.to_ascii_lowercase();
            if text.contains("include") || text.contains("[extensions") {
                return None;
            }
            Some((
                pinned_root,
                pinned_git_dir,
                owner_uid,
                config,
                read_bounded_regular_bytes(&git_dir.join("packed-refs")).ok()?,
            ))
        };
        match capture() {
            Some((root, git_dir, owner_uid, config, packed_refs)) => Ok(Self {
                repository,
                root,
                git_dir,
                owner_uid,
                config,
                packed_refs,
            }),
            None => Err(repository),
        }
    }

    fn matches(&self, root: &Path) -> bool {
        let git_dir = root.join(".git");
        nix::unistd::geteuid().as_raw() == self.owner_uid
            && Self::same_directory(&self.root, root, self.owner_uid)
            && Self::same_directory(&self.git_dir, &git_dir, self.owner_uid)
            && self.repository.path() == git_dir
            && fs::symlink_metadata(git_dir.join("commondir")).is_err_and(|error| {
                error.kind() == std::io::ErrorKind::NotFound
            })
            // These are direct children of the just-checked .git directory;
            // retain the no-follow file check without walking root ancestors
            // twice more for every reservation.
            && read_bounded_regular_bytes(&git_dir.join("config"))
                .is_ok_and(|current| current.as_ref() == Some(&self.config))
            // libgit2 caches packed references by a filesystem stamp. Exact
            // bytes also catch in-place edits that preserve size and mtime.
            && read_bounded_regular_bytes(&git_dir.join("packed-refs"))
                .is_ok_and(|current| current == self.packed_refs)
    }

    fn fresh_objects(&self) -> crate::Result<(Repository, Option<Oid>)> {
        // A Repository retains decoded objects. Reusing those objects could
        // conceal a removed/corrupt blob while HEAD is unchanged. Use the
        // discovered reference location but an empty object cache per row.
        let head = match self.repository.head() {
            Ok(head) => Some(
                head.target()
                    .ok_or_else(|| invalid("unresolved archive HEAD"))?,
            ),
            Err(error)
                if matches!(
                    error.code(),
                    git2::ErrorCode::UnbornBranch | git2::ErrorCode::NotFound
                ) =>
            {
                None
            }
            Err(error) => return Err(error.into()),
        };
        let objects = self.repository.commondir().join("objects");
        // A missing alternate is silently ignored by libgit2. The primary
        // archive object directory must still exist, including for an unborn
        // HEAD, before any publication can be considered.
        if !fs::metadata(&objects)?.is_dir() {
            return Err(invalid("archive object directory is not a directory"));
        }
        let Some(objects) = objects.to_str() else {
            return Err(invalid("archive object directory is not UTF-8"));
        };
        let odb = git2::Odb::new_ext(self.repository.object_format())?;
        odb.add_disk_alternate(objects)?;
        Ok((Repository::from_odb(odb)?, head))
    }
}

impl PassVerification {
    fn for_batch() -> Self {
        Self {
            reuse: true,
            ..Self::default()
        }
    }

    /// The reservation file in HEAD.
    fn committed(
        &self,
        repo: &Repository,
        tree: Option<&git2::Tree<'_>>,
        relative: &str,
    ) -> crate::Result<Option<Artifact>> {
        if self.reuse {
            committed_artifact_in(&self.directories, repo, tree, relative)
        } else {
            committed_artifact(repo, tree, relative)
        }
    }

    fn repository(&mut self, root: &Path) -> crate::Result<(Repository, Option<Oid>)> {
        #[cfg(unix)]
        {
            if self.reuse
                && self
                    .repository
                    .as_ref()
                    .is_some_and(|cached| cached.matches(root))
            {
                return self
                    .repository
                    .as_ref()
                    .expect("matched repository")
                    .fresh_objects();
            }
            self.repository = None;
        }
        self.project = None;
        #[cfg(test)]
        {
            self.discoveries += 1;
        }
        let repository = Repository::open(root)?;
        #[cfg(unix)]
        let repository = if self.reuse {
            match PassRepository::capture(repository, root) {
                Ok(cached) => {
                    let result = cached.fresh_objects();
                    self.repository = Some(cached);
                    return result;
                }
                Err(repository) => repository,
            }
        } else {
            repository
        };
        let head = match repository.head() {
            Ok(head) => Some(
                head.target()
                    .ok_or_else(|| invalid("unresolved archive HEAD"))?,
            ),
            Err(error)
                if matches!(
                    error.code(),
                    git2::ErrorCode::UnbornBranch | git2::ErrorCode::NotFound
                ) =>
            {
                None
            }
            Err(error) => return Err(error.into()),
        };
        Ok((repository, head))
    }

    fn verify_project(
        &mut self,
        repo: &Repository,
        tree: Option<&git2::Tree<'_>>,
        path: &Path,
        relative: &str,
        source: &ReleaseSource,
    ) -> crate::Result<()> {
        let working = read_verification_bytes(path)?;
        let committed = committed_verification_bytes(repo, tree, relative)?;
        if self.project.as_ref().is_some_and(|cached| {
            cached.path == path
                && cached.slug == source.project_slug
                && cached.human_key == source.artifact["project"]
                && cached.working == working
                && cached.committed == committed
        }) {
            return Ok(());
        }
        self.project = None;
        #[cfg(test)]
        {
            self.project_decodes += 1;
        }
        for bytes in [working.as_ref(), committed.as_ref()].into_iter().flatten() {
            let metadata: Value = serde_json::from_slice(bytes)?;
            if !metadata.is_object()
                || metadata["slug"] != source.project_slug
                || metadata["human_key"] != source.artifact["project"]
            {
                return Err(invalid(
                    "archived project identity conflicts with reservation source; preserved",
                ));
            }
        }
        if self.reuse {
            self.project = Some(VerifiedProject {
                path: path.to_path_buf(),
                slug: source.project_slug.clone(),
                human_key: source.artifact["project"].clone(),
                working,
                committed,
            });
        }
        Ok(())
    }
}

fn read_verification_bytes(path: &Path) -> crate::Result<Option<Vec<u8>>> {
    if crate::path_existing_prefix_has_symlink(path)? {
        return Err(invalid("reservation verification path contains a symlink"));
    }
    read_bounded_regular_bytes(path)
}

fn read_bounded_regular_bytes(path: &Path) -> crate::Result<Option<Vec<u8>>> {
    let file = match mcp_agent_mail_core::disk::open_regular_file_no_follow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_ARTIFACT_BYTES as u64 {
        return Err(invalid(
            "reservation verification file exceeds the byte bound",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ARTIFACT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(invalid(
            "reservation verification file exceeds the byte bound",
        ));
    }
    Ok(Some(bytes))
}

fn committed_verification_bytes(
    repo: &Repository,
    tree: Option<&git2::Tree<'_>>,
    path: &str,
) -> crate::Result<Option<Vec<u8>>> {
    let Some(tree) = tree else { return Ok(None) };
    let entry = match tree.get_path(Path::new(path)) {
        Ok(entry) => entry,
        Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if entry.kind() != Some(ObjectType::Blob) || !matches!(entry.filemode(), 0o100644 | 0o100755) {
        return Err(invalid("committed project metadata is not a regular file"));
    }
    let (size, kind) = repo.odb()?.read_header(entry.id())?;
    if kind != ObjectType::Blob || size > MAX_ARTIFACT_BYTES {
        return Err(invalid("committed project metadata exceeds the byte bound"));
    }
    let bytes = repo.find_blob(entry.id())?.content().to_vec();
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(invalid("committed project metadata exceeds the byte bound"));
    }
    Ok(Some(bytes))
}

#[allow(clippy::too_many_arguments)]
fn publish_release(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    original: &ReleaseSource,
    targets: ReleaseTargets,
    admission: ReleaseAdmission<'_>,
    attempted: &mut bool,
    archive_state: &mut ReservationArchiveState,
    verification: &mut PassVerification,
) -> Result<bool, ReleaseFailure> {
    // Pool checkout may wait for capacity or connection validation. Never
    // retain the global archive fence while waiting: a current borrower may
    // itself need that fence before it can return the only source connection.
    let checkout = pool.acquire(cx);
    #[cfg(test)]
    let checkout = tests::observe_checkout_pending(checkout);
    let conn = outcome(block_on(checkout)).map_err(ReleaseFailure::source_unavailable)?;
    let mut conn = Some(conn);
    // Keep typed admission failures until the scheduler has distinguished
    // retryable contention from conflicting source/archive evidence.
    let fence = match admission {
        ReleaseAdmission::Immediate => repair_lock::try_admit(cx),
        // Only retained debt requests a cooperative turn. Ordinary discovery
        // and request-path closeout still refuse a busy fence immediately.
        // Preserve checkout-before-fence ordering; this source connection is
        // retained for at most the bounded admission wait, never an unbounded
        // fence lock. The live release is reread after admission below.
        ReleaseAdmission::RetainedRetry(stop) => {
            repair_lock::admit_retry(|| stop.load(Ordering::Acquire) || cx.checkpoint().is_err())
        }
    }
    .map_err(ReleaseFailure::publication_admission)?;
    // A verified release must not look like a physical mutation to readers
    // of the archive epoch. Retain exclusion continuously, but stamp the two
    // epoch edges only for cold setup or an actual publication. The prepared
    // open never creates paths, even if the project moved under us.
    let mut verification_fence = Some(fence);
    let mut mutation = None;
    let mut begin_mutation = || -> crate::Result<()> {
        if let Some(held) = verification_fence.take() {
            mutation = Some(held.begin(&config.storage_root)?);
        }
        Ok(())
    };
    let archive = match crate::open_prepared_reservation_archive(config, &original.project_slug) {
        Ok(archive) => archive,
        Err(StorageError::LockContention { .. }) => {
            begin_mutation()?;
            crate::ensure_archive(config, &original.project_slug)?
        }
        Err(error) => return Err(error.into()),
    };
    let mut source_transient = false;
    let result = repair_lock::with_release_verification_lock(cx, &archive, || {
        // A source captured before checkout or lock admission is not enough:
        // re-read the current generation and release under the archive locks.
        let source = read_source_connection(
            conn.as_ref().expect("retained source connection"),
            original.id,
        )
        .map_err(|error| {
            source_transient |= error.transient;
            invalid(error.detail)
        })?;
        if source.as_ref() != Some(original) {
            return Err(invalid(
                "reservation source/generation changed before publication; deferred",
            ));
        }
        let repo_root = crate::archive_repo_root_checked(&archive)?;
        let (repo, head) = verification.repository(repo_root)?;
        let tree = head
            .map(|head| repo.find_object(head, None)?.peel_to_tree())
            .transpose()?;
        let targets = prepare_release_targets(
            &archive,
            &repo,
            tree.as_ref(),
            original,
            targets,
            archive_state,
            verification,
        )?
        .targets;
        if targets.iter().all(|target| {
            target.committed_matches
                && target
                    .working
                    .as_ref()
                    .is_some_and(|working| working.bytes == target.bytes)
        }) {
            return Ok(false);
        }
        // Recheck both live source and exact working bytes immediately before
        // replacing anything. The outer source lease prevents DB promotion;
        // terminal release is monotone within that generation.
        let current = read_source_connection(
            conn.as_ref().expect("retained source connection"),
            original.id,
        )
        .map_err(|error| {
            source_transient |= error.transient;
            invalid(error.detail)
        })?;
        if current.as_ref() != Some(original) {
            return Err(invalid(
                "reservation source changed during artifact verification; deferred",
            ));
        }
        // Both authoritative observations are complete. Return this reader
        // before file publication and Git I/O, without another pool checkout
        // inside the publication window.
        drop(conn.take());
        for target in &targets {
            if read_artifact(&target.path)?
                .as_ref()
                .map(|artifact| &artifact.bytes)
                != target.working.as_ref().map(|artifact| &artifact.bytes)
            {
                return Err(invalid(
                    "reservation artifact changed during verification; preserved",
                ));
            }
        }
        // Transfer the already-held fence to the native mutation guard. Never
        // unlock, reacquire, or wait for a publisher while holding the project.
        begin_mutation()?;
        *attempted = true;
        for target in &targets {
            if target
                .working
                .as_ref()
                .is_none_or(|working| working.bytes != target.bytes)
            {
                crate::ensure_parent_dir(&target.path)?;
                crate::atomic_write_bytes(&target.path, &target.bytes, true)?;
            }
        }
        let paths = targets
            .iter()
            .map(|target| target.relative.as_str())
            .collect::<Vec<_>>();
        crate::commit_paths_with_retry(
            repo_root,
            config,
            &format!("repair: reservation {} release", original.id),
            &paths,
        )?;
        let verified = Repository::open(repo_root)?;
        let tree = head_tree(&verified)?
            .ok_or_else(|| invalid("reservation release commit lacks HEAD"))?;
        for target in targets {
            let entry = tree.get_path(Path::new(&target.relative))?;
            if entry.kind() != Some(ObjectType::Blob)
                || !matches!(entry.filemode(), 0o100644 | 0o100755)
                || entry.id() != Oid::hash_object(ObjectType::Blob, &target.bytes)?
                || verified.find_blob(entry.id())?.content() != target.bytes
            {
                return Err(invalid(
                    "reservation release Git verification failed; files retained",
                ));
            }
        }
        Ok(true)
    });
    drop(mutation);
    drop(verification_fence);
    if source_transient {
        // Both archive locks are released before closing a failed reader.
        // Healthy readers (including source conflicts) remain reusable.
        if let Some(conn) = conn.take() {
            mcp_agent_mail_db::close_db_conn(
                conn.detach(),
                "failed reservation release publication source read",
            );
        }
    }
    result.map_err(|error| {
        let mut failure = ReleaseFailure::from(error);
        failure.transient |= source_transient;
        failure
    })
}

/// Reconcile one released row's generation-stamped artifact from live state.
///
/// `expected_generation` must be captured from the same mailbox before the
/// release mutation. The returned row supplies immutable identity, not an
/// archive payload: the effective release and current metadata are re-read.
/// Missing generation authority, a replaced identity, and an active live row
/// cannot authorize publication. No digest or unstamped alias is read or written.
///
/// This is synchronous, bounded to one reservation, and never queues captured
/// bytes. On failure the DB release remains authoritative for the background
/// history reconciler. `Ok(false)` means the verified artifact already matches;
/// `Ok(true)` means its exact bytes were verified in Git after publication.
/// Recovery promotion or admission contention defers repair before DB/archive
/// access. In particular, a replay caller's existing writer lease must never
/// wait for a promotion that is itself trying to drain that caller.
/// Project mutex/flock contention shares a short acquisition budget. A timeout
/// leaves the database release authoritative for a later history repair pass.
/// The global publication fence is tried without waiting before archive access;
/// a busy fence leaves mutation epochs unchanged and retains no repair window.
pub fn reconcile_released_reservation(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    reservation: &FileReservationRow,
    expected_generation: &str,
) -> Result<bool, String> {
    cx.checkpoint()
        .map_err(|_| "reservation reconciliation cancelled".to_string())?;
    if expected_generation.is_empty()
        || expected_generation.len() > 128
        || !expected_generation
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("targeted release repair requires a valid captured generation".into());
    }
    let id = reservation
        .id
        .filter(|id| *id > 0)
        .ok_or("targeted release repair requires a positive reservation identity")?;
    if mcp_agent_mail_core::global_metrics()
        .system
        .disk_pressure_level
        .load()
        >= mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64()
    {
        return Err("disk pressure defers targeted reservation archive repair".into());
    }
    let write_activity =
        mcp_agent_mail_db::write_barrier::try_begin_write_activity().ok_or_else(|| {
            "reservation reconciliation deferred: recovery promotion or admission contention"
                .to_string()
        })?;
    validate_source(pool, config)?;
    if corruption_circuit_breaker().is_tripped() {
        return Err("reservation reconciliation refused: corruption breaker open".into());
    }
    {
        let conn = outcome(block_on(pool.acquire(cx)))?;
        let mode = conn
            .query_sync("PRAGMA query_only", &[])
            .map_err(source_error)?;
        if mode.first().and_then(|row| row.get_as::<i64>(0).ok()) != Some(0) {
            return Err("query-only snapshots cannot authorize reservation archive repair".into());
        }
    }
    let source = read_source(cx, pool, id)
        .map_err(|error| error.to_string())?
        .ok_or("captured reservation has no live terminal release authority")?;
    let source_revision = crate::reservation_publication_revision(id, &source.artifact)
        .map_err(|error| error.to_string())?;
    if source.generation.as_deref() != Some(expected_generation)
        || source.project_id != reservation.project_id
        || source.agent_id != reservation.agent_id
        || timestamp(&source.artifact["created_ts"]) != Some(reservation.created_ts)
        || source.artifact["path_pattern"].as_str() != Some(reservation.path_pattern.trim())
        || reservation.revision < 0
        || source_revision < reservation.revision
        || (source.artifact["exclusive"].as_bool().map(i64::from) != Some(reservation.exclusive)
            && source_revision <= reservation.revision)
    {
        let result = Err(ReleaseFailure::from(
            "captured release identity or generation changed; archive preserved",
        ));
        drop(write_activity);
        log_release_decision(&source, &ReservationArchiveState::default(), &result);
        return result.map_err(|error| error.to_string());
    }
    let mut archive_state = ReservationArchiveState::default();
    let result = publish_release(
        cx,
        pool,
        config,
        &source,
        ReleaseTargets::StableOnly,
        ReleaseAdmission::Immediate,
        &mut false,
        &mut archive_state,
        &mut PassVerification::default(),
    );
    drop(write_activity);
    log_release_decision(&source, &archive_state, &result);
    result.map_err(|error| error.to_string())
}

fn log_release_decision(
    source: &ReleaseSource,
    archive_state: &ReservationArchiveState,
    result: &Result<bool, ReleaseFailure>,
) {
    tracing::info!(target: "maintenance", event = "reservation_release_reconcile",
        reservation_id = source.id, project = %source.project_slug,
        generation = ?source.generation, db_state = "released",
        archive_state = ?archive_state,
        action = "verify_terminal_release", outcome = ?result,
        "reservation archive release reconciliation decision");
}

/// Repair terminal releases without client reads or reservation mutations.
///
/// A pass selects at most 32 IDs and attempts at most four publications across
/// retained retries, unexpired releases and finite history. Retries consume at
/// most eight selected IDs and two writes. The checkpointed maintenance owner
/// also caps retained retries at two bounded fence admissions (50 ms each),
/// leaving both scan lanes a write slot. With no retry work the original
/// two-priority/two-history split remains. Duplicate scan IDs cannot bypass
/// retry cooldown or publish twice. Retained maintenance retries register for
/// the same cooperative execution opportunities as message repair; contention never
/// authorizes breaking a live fence or discarding unrepaired release debt.
/// A busy global fence ends the pass after retaining the first blocked ID.
/// Further passes probe that fence before revisiting any ID while it is held.
///
/// A bounded FIFO retains transient archive failures until reread from live
/// source; a full queue stops fresh scan advancement rather than evicting debt.
/// Generation/identity conflicts, oversized artifacts and symlinks remain on
/// finite history for manual review, not the contention retry lane. Retry debt
/// is process-local; restarting safely starts new finite source scans.
/// Source connections are acquired before archive locks and released before
/// Git I/O. Each selection and individual publication has its own source
/// admission lease; recovery promotion can proceed between items. Checkpoint
/// preparation holds no database activity, and its atomic publication rechecks
/// the live source binding under a fresh lease.
/// Closed or contended admission defers without advancing cursors or retries.
pub fn reconcile_reservation_releases(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    cursor: &mut ReservationReconcileCursor,
    stop: &AtomicBool,
) -> Result<ReservationReconcileReport, String> {
    retry::run(cx, pool, config, cursor, stop)
}

#[cfg(test)]
mod tests {
    use super::super::RESERVATION_SOURCE_SQL as SOURCE_SQL;
    use super::*;
    use mcp_agent_mail_db::sqlmodel_core::Value as SqlValue;

    // Execute the previous statement beside the new production query against
    // the same runtime DB; preserve all projected values and refusals without
    // making machine-dependent timing a unit-test gate.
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
            conn.query_sync(sql, &[id.into(), MAX_SOURCE_BYTES.into()])
                .unwrap()
                .iter()
                .map(|row| row.values().cloned().collect())
                .collect()
        };
        assert_eq!(project(SOURCE_SQL), project(PREVIOUS_SOURCE_SQL), "id={id}");
    }

    std::thread_local! {
        static CHECKOUT_PENDING: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> =
            const { std::cell::RefCell::new(None) };
        static SOURCE_READ_PANIC: std::cell::Cell<Option<(i64, bool, usize)>> =
            const { std::cell::Cell::new(None) };
        static DISCOVERY_READ_FAULT: std::cell::Cell<Option<(usize, bool)>> =
            const { std::cell::Cell::new(None) };
    }

    pub(super) struct DiscoveryReadFault;

    impl DiscoveryReadFault {
        pub(super) fn new(query: usize, panic: bool) -> Self {
            assert!(query > 0);
            DISCOVERY_READ_FAULT.with(|slot| {
                assert!(slot.get().is_none());
                slot.set(Some((query, panic)));
            });
            Self
        }

        pub(super) fn assert_triggered(&self) {
            assert!(DISCOVERY_READ_FAULT.with(|slot| slot.get().is_none()));
        }
    }

    impl Drop for DiscoveryReadFault {
        fn drop(&mut self) {
            DISCOVERY_READ_FAULT.with(|slot| slot.set(None));
        }
    }

    pub(super) fn discovery_read_fault(conn: &DbConn) -> Result<(), ReleaseFailure> {
        let fault = DISCOVERY_READ_FAULT.with(|slot| {
            let (remaining, panic) = slot.get()?;
            slot.set((remaining > 1).then_some((remaining.saturating_sub(1), panic)));
            (remaining == 1).then_some(panic)
        });
        let Some(panic) = fault else {
            return Ok(());
        };
        // Connection-local state proves the one-slot pool discards this reader;
        // no DB row, source result, archive operation or Git result is mocked.
        conn.execute_raw("PRAGMA query_only = ON").unwrap();
        assert_eq!(
            conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                .get_as::<i64>(0)
                .unwrap(),
            1
        );
        assert!(!panic, "private-reservation-discovery-panic-payload");
        conn.query_sync("SELECT * FROM missing_reservation_discovery_probe", &[])
            .map(|_| ())
            .map_err(ReleaseFailure::source_unavailable)
    }

    // An owned, one-shot unwind at a real read boundary; no source result or
    // publication result is substituted. query_only witnesses reader disposal.
    pub(super) fn source_read_panic(conn: &DbConn, id: i64, after_projection: bool) {
        let fail = SOURCE_READ_PANIC.with(|slot| {
            let Some((target, after, remaining)) = slot.get() else {
                return false;
            };
            if (id, after_projection) != (target, after) {
                return false;
            }
            slot.set((remaining > 1).then_some((target, after, remaining - 1)));
            remaining == 1
        });
        if fail {
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            panic!("private-reservation-source-panic-payload");
        }
    }

    // Observe an actual pending pool checkout without injecting an error or
    // changing its completion. Only the current test thread can arm the probe.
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

    fn exercise_checkout_wait(changed_generation: bool) {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let held = outcome(block_on(pool.acquire(cx))).unwrap();
            let worker_pool = pool.clone();
            let worker_config = config.clone();
            let (pending_tx, pending_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                CHECKOUT_PENDING.with(|slot| {
                    *slot.borrow_mut() = Some(pending_tx);
                });
                let _activity = mcp_agent_mail_db::write_barrier::try_begin_write_activity()
                    .expect("uncontended source admission");
                publish_release(
                    &Cx::for_testing(),
                    &worker_pool,
                    &worker_config,
                    &source,
                    ReleaseTargets::WithOwnedAliases,
                    ReleaseAdmission::Immediate,
                    &mut false,
                    &mut ReservationArchiveState::default(),
                    &mut PassVerification::default(),
                )
            });
            let pending = pending_rx.recv_timeout(std::time::Duration::from_secs(5));
            // These observations precede releasing the actual sole DB reader.
            // The old lock order retained the archive fence during this wait.
            let fence_available = crate::ARCHIVE_PUBLICATION_FENCE.try_lock().is_ok();
            let archive_absent = !config.storage_root.join(".git").exists();
            if changed_generation {
                held.execute_raw("UPDATE db_identity SET generation_id='ccdd' WHERE singleton=0")
                    .unwrap();
            }
            drop(held);
            let result = worker.join().unwrap();
            pending.expect("observe an actual pending single-connection checkout");
            assert!(
                fence_available,
                "DB checkout retained the global archive fence"
            );
            assert!(
                archive_absent,
                "archive initialized before source checkout completed"
            );
            let relative = "projects/project/file_reservations/id-401-gaabb.json";
            if changed_generation {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("source/generation changed")
                );
                assert!(!config.storage_root.join(relative).exists());
            } else {
                assert!(result.unwrap());
                let bytes = fs::read(config.storage_root.join(relative)).unwrap();
                let artifact: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(timestamp(&artifact["released_ts"]), Some(5_000_000));
                assert_eq!(artifact["db_generation"], "aabb");
                let repo = Repository::open(&config.storage_root).unwrap();
                let tree = head_tree(&repo).unwrap().unwrap();
                assert_eq!(
                    committed_artifact(&repo, Some(&tree), relative)
                        .unwrap()
                        .unwrap()
                        .bytes,
                    bytes,
                );
            }
        });
    }

    #[test]
    fn source_checkout_wait_does_not_block_unrelated_archive_publication() {
        exercise_checkout_wait(false);
    }

    #[test]
    fn source_changed_during_checkout_cannot_publish_captured_release() {
        exercise_checkout_wait(true);
    }

    #[test]
    fn progress_round_trips_and_keeps_the_latest_repair_across_owners() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(read_progress(root.path()), None);
        let repaired = ReservationReconcileProgress {
            pid: 1,
            pass_us: 100,
            last_repair_us: Some(90),
        };
        record_progress(root.path(), &repaired).unwrap();
        assert_eq!(read_progress(root.path()), Some(repaired));
        // A second owner whose passes repair nothing must not erase the
        // first one's evidence of progress.
        let idle = ReservationReconcileProgress {
            pid: 2,
            pass_us: 200,
            last_repair_us: None,
        };
        record_progress(root.path(), &idle).unwrap();
        assert_eq!(
            read_progress(root.path()),
            Some(ReservationReconcileProgress {
                last_repair_us: Some(90),
                ..idle
            })
        );
        // A repair time from the future (written before the clock was
        // stepped back) is dropped, not kept "recent" forever by the merge.
        let future = ReservationReconcileProgress {
            pid: 3,
            pass_us: 300 + 10 * PROGRESS_CLOCK_SKEW_US,
            last_repair_us: Some(300 + 10 * PROGRESS_CLOCK_SKEW_US),
        };
        record_progress(root.path(), &future).unwrap();
        let after_step_back = ReservationReconcileProgress {
            pid: 4,
            pass_us: 400,
            last_repair_us: None,
        };
        record_progress(root.path(), &after_step_back).unwrap();
        assert_eq!(read_progress(root.path()), Some(after_step_back));
        // Garbage reads as absent rather than as progress.
        fs::write(progress_path(root.path()), b"not json").unwrap();
        assert_eq!(read_progress(root.path()), None);
    }

    #[cfg(unix)]
    #[test]
    fn progress_preserves_legacy_staging_symlink_and_foreign_bytes() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let sentinel = elsewhere.path().join("operator-data");
        fs::write(&sentinel, b"keep operator data intact").unwrap();
        let doctor = root.path().join("doctor");
        fs::create_dir(&doctor).unwrap();
        let legacy_stage = doctor.join(format!(".{PROGRESS_FILE}.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&sentinel, &legacy_stage).unwrap();
        let progress = ReservationReconcileProgress {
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
    fn progress_defers_locked_merge_and_preserves_other_owner_repair() {
        let root = tempfile::tempdir().unwrap();
        let repaired = ReservationReconcileProgress {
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
        let idle = ReservationReconcileProgress {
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
            Some(ReservationReconcileProgress {
                last_repair_us: Some(90),
                ..idle
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn progress_refuses_a_symlinked_doctor_directory() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("doctor")).unwrap();
        let progress = ReservationReconcileProgress {
            pid: 1,
            pass_us: 1,
            last_repair_us: None,
        };
        assert!(record_progress(root.path(), &progress).is_err());
        assert!(fs::read_dir(elsewhere.path()).unwrap().next().is_none());
    }

    pub(super) fn fixture(test: impl FnOnce(&Cx, &DbPool, &Config)) {
        // These assertions require uncontended admission unless the test
        // explicitly creates contention. The publication fence is global to
        // the process, so unrelated parallel storage tests cannot share it.
        if isolated_admission_test() {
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
            conn.execute_raw("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) \
                VALUES(401, 71, 81, 'src/*.rs', 1, 'release-test', 1000000, 9000000, NULL)").unwrap();
            // The ledger is authoritative even if the hot released_ts is NULL.
            conn.execute_raw("INSERT INTO file_reservation_releases(reservation_id, released_ts) VALUES(401, 5000000)").unwrap();
            drop(conn);
            test(&cx, &pool, &config);
        });
    }

    pub(super) fn seed_artifact(
        config: &Config,
        source: &ReleaseSource,
        generation: &str,
        corrupt_identity: bool,
    ) -> (PathBuf, Vec<u8>) {
        let archive = crate::ensure_archive(config, &source.project_slug).unwrap();
        let mut value = source.artifact.clone();
        value["released_ts"] = Value::Null;
        value["db_generation"] = json!(generation);
        value["operator_note"] = json!("preserve this note");
        if corrupt_identity {
            value["created_ts"] = json!("1970-01-01T00:00:02Z");
        }
        let path = archive
            .root
            .join("file_reservations")
            .join(reservation_artifact_filename(Some(generation), source.id));
        crate::ensure_parent_dir(&path).unwrap();
        let bytes = serde_json::to_vec_pretty(&value).unwrap();
        fs::write(&path, &bytes).unwrap();
        (path, bytes)
    }

    #[test]
    fn release_source_point_lookup_preserves_projection_with_unrelated_history() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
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
            conn.execute_raw("INSERT INTO file_reservations(id,project_id,agent_id,path_pattern,\"exclusive\",reason,created_ts,expires_ts,released_ts) VALUES(402,71,81,'docs/*.md',0,'legacy-hot',2000000,10000000,6000000)").unwrap();

            for id in [401, 402, 1_000, 1_001, 3_047, 9_999] {
                assert_source_projection_unchanged(&conn, id);
            }
            let source = read_source_connection(&conn, 401).unwrap().unwrap();
            assert_eq!(
                (source.id, source.project_id, source.agent_id),
                (401, 71, 81)
            );
            assert_eq!(source.project_slug, "project");
            assert_eq!(source.generation.as_deref(), Some("aabb"));
            assert_eq!(
                source.artifact,
                json!({
                    "id": 401, "project": "/project", "agent": "BlueLake",
                    "path_pattern": "src/*.rs", "exclusive": true, "reason": "release-test", "revision": 0,
                    "created_ts": mcp_agent_mail_db::micros_to_iso(1_000_000),
                    "expires_ts": mcp_agent_mail_db::micros_to_iso(9_000_000),
                    "released_ts": mcp_agent_mail_db::micros_to_iso(5_000_000),
                    "db_generation": "aabb",
                })
            );
            let legacy = read_source_connection(&conn, 402).unwrap().unwrap();
            assert_eq!(
                legacy.artifact,
                json!({
                    "id": 402, "project": "/project", "agent": "BlueLake",
                    "path_pattern": "docs/*.md", "exclusive": false, "reason": "legacy-hot", "revision": 0,
                    "created_ts": mcp_agent_mail_db::micros_to_iso(2_000_000),
                    "expires_ts": mcp_agent_mail_db::micros_to_iso(10_000_000),
                    "released_ts": mcp_agent_mail_db::micros_to_iso(6_000_000),
                    "db_generation": "aabb",
                })
            );
            let other = read_source_connection(&conn, 1_000).unwrap().unwrap();
            assert_eq!((other.project_id, other.agent_id), (72, 82));
            assert_eq!(other.artifact["agent"], "RedFox");
            assert_eq!(other.artifact["project"], "/other-project");
            assert!(read_source_connection(&conn, 1_001).unwrap().is_none());
            assert!(!read_source_connection(&conn, 9_999).unwrap_err().transient);

            // A hot timestamp must not replace the release ledger's authority.
            conn.execute_raw("UPDATE file_reservations SET released_ts = 4000000 WHERE id = 401")
                .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            assert_eq!(read_source_connection(&conn, 401).unwrap().unwrap(), source);
            conn.execute_raw(
                "UPDATE file_reservation_releases SET released_ts = 0 WHERE reservation_id = 401",
            )
            .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            assert!(read_source_connection(&conn, 401).unwrap().is_none());
            conn.execute_raw("UPDATE file_reservations SET released_ts = 'invalid' WHERE id = 402")
                .unwrap();
            assert_source_projection_unchanged(&conn, 402);
            assert!(read_source_connection(&conn, 402).unwrap().is_none());
            assert!(!config.storage_root.join(".git").exists());
        });
    }

    #[test]
    fn release_source_point_lookup_preserves_byte_bound_and_holder_authority() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            // Includes the ledger timestamp even though the hot column is NULL.
            // UTF-8 must be limited by bytes before Rust materializes the row.
            let fixed_bytes = [
                "src/*.rs", "project", "/project", "BlueLake", "1000000", "9000000", "1",
                "5000000", "aabb", "0",
            ]
            .into_iter()
            .map(str::len)
            .sum::<usize>();
            let reason_bytes = usize::try_from(MAX_SOURCE_BYTES).unwrap() - fixed_bytes;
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
            conn.execute_raw("UPDATE file_reservations SET reason = 'release-test' WHERE id = 401")
                .unwrap();

            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(72, 'other-project', '/other-project', 1)").unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(82, 72, 'RedFox', 'test', 'test', 1, 1)").unwrap();
            conn.execute_raw("UPDATE file_reservations SET agent_id = 82 WHERE id = 401")
                .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            let foreign_holder = read_source_connection(&conn, 401).unwrap_err();
            assert!(!foreign_holder.transient);
            assert!(foreign_holder.detail.contains("holder authority"));
            conn.execute_raw("UPDATE file_reservations SET agent_id = 81 WHERE id = 401")
                .unwrap();
            conn.execute_raw("UPDATE db_identity SET generation_id = '' WHERE singleton = 0")
                .unwrap();
            assert_source_projection_unchanged(&conn, 401);
            let invalid_generation = read_source_connection(&conn, 401).unwrap_err();
            assert!(!invalid_generation.transient);
            assert!(invalid_generation.detail.contains("generation is invalid"));
            assert!(!config.storage_root.join(".git").exists());
        });
    }

    #[test]
    fn source_panics_preserve_release_retry_and_allow_other_releases_to_converge() {
        if isolated_admission_test() {
            return;
        }
        for after_projection in [false, true] {
            // Discovery, locked source revalidation, and the final recheck
            // before publication are each isolated from archive mutations.
            for read_number in 1..=3 {
                fixture(|cx, pool, config| {
                    let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                    conn.execute_raw("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) \
                        VALUES(402, 71, 81, 'other/*.rs', 1, 'unaffected', 1000000, 9000000, 6000000)").unwrap();
                    drop(conn);
                    let source = read_source(cx, pool, 401).unwrap().unwrap();
                    let (path, before) = seed_artifact(config, &source, "aabb", false);
                    SOURCE_READ_PANIC.with(|slot| {
                        slot.set(Some((401, after_projection, read_number)));
                    });
                    let mut cursor = ReservationReconcileCursor::default();
                    let stop = AtomicBool::new(false);
                    let report =
                        reconcile_reservation_releases(cx, pool, config, &mut cursor, &stop)
                            .unwrap();
                    assert_eq!(
                        (
                            report.scanned,
                            report.repaired,
                            report.deferred_transient,
                            report.retry_len
                        ),
                        (2, 1, 1, 1),
                        "{report:?}"
                    );
                    assert!(!report.interrupted);
                    assert_eq!(
                        fs::read(&path).unwrap(),
                        before,
                        "failed source cannot publish"
                    );
                    let relative = "projects/project/file_reservations/id-402-gaabb.json";
                    let bytes = fs::read(config.storage_root.join(relative)).unwrap();
                    let repo = Repository::open(&config.storage_root).unwrap();
                    let tree = repo.head().unwrap().peel_to_tree().unwrap();
                    let entry = tree.get_path(Path::new(relative)).unwrap();
                    assert_eq!(repo.find_blob(entry.id()).unwrap().content(), bytes);
                    let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                    assert_eq!(
                        conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                            .get_as::<i64>(0)
                            .unwrap(),
                        0
                    );
                    conn.execute_raw("UPDATE file_reservations SET reason = 'fresh source after panic' WHERE id = 401").unwrap();
                    drop(conn);
                    let recovered =
                        reconcile_reservation_releases(cx, pool, config, &mut cursor, &stop)
                            .unwrap();
                    assert_eq!(
                        (recovered.repaired, recovered.retry_len, recovered.deferred),
                        (1, 0, 0)
                    );
                    let bytes = fs::read(&path).unwrap();
                    let repaired: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(repaired["released_ts"], source.artifact["released_ts"]);
                    assert_eq!(repaired["reason"], "fresh source after panic");
                    assert_eq!(repaired["operator_note"], "preserve this note");
                    let tree = repo.head().unwrap().peel_to_tree().unwrap();
                    let relative = crate::rel_path_cached(&config.storage_root, &path).unwrap();
                    let entry = tree.get_path(Path::new(&relative)).unwrap();
                    assert_eq!(repo.find_blob(entry.id()).unwrap().content(), bytes);
                    let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                    let rows = conn
                        .query_sync(
                            "SELECT released_ts FROM file_reservations WHERE id = 401",
                            &[],
                        )
                        .unwrap();
                    assert_eq!(
                        rows[0].get_as::<Option<i64>>(0).unwrap(),
                        None,
                        "repair cannot rewrite mailbox state"
                    );
                    drop(conn);
                    assert_eq!(
                        reconcile_reservation_releases(cx, pool, config, &mut cursor, &stop)
                            .unwrap()
                            .repaired,
                        0
                    );
                    assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
                });
            }
        }
    }

    #[test]
    fn source_panic_error_is_redacted_and_release_conflicts_keep_the_reader() {
        fixture(|cx, pool, _| {
            SOURCE_READ_PANIC.with(|slot| slot.set(Some((401, true, 1))));
            let failure = read_source(cx, pool, 401).unwrap_err();
            assert!(failure.transient);
            assert!(failure.detail.contains("panicked"));
            assert!(
                !failure
                    .detail
                    .contains("private-reservation-source-panic-payload")
            );
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                0
            );
            conn.execute_raw(
                "UPDATE db_identity SET generation_id = 'not-a-generation' WHERE singleton = 0",
            )
            .unwrap();
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            drop(conn);
            let failure = read_source(cx, pool, 401).unwrap_err();
            assert!(
                !failure.transient,
                "conflicting release authority is not an engine panic"
            );
            assert!(failure.detail.contains("generation is invalid"));
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                1
            );
            conn.execute_raw("PRAGMA query_only = OFF").unwrap();
        });
    }

    #[test]
    fn released_ledger_repairs_expired_artifact_and_commits_idempotently() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, _) = seed_artifact(config, &source, "aabb", false);
            let mut cursor = ReservationReconcileCursor::default();
            let report = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(report.repaired, 1);
            assert_eq!(report.deferred, 0);
            assert_eq!(report.verified_releases, 0);
            let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(value["released_ts"], source.artifact["released_ts"]);
            assert_eq!(value["operator_note"], "preserve this note");
            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().target().unwrap();
            let epoch_path = repo.path().join(crate::ARCHIVE_EPOCH_FILE_NAME);
            let before = crate::archive_mutation_epoch();
            let token = fs::read(&epoch_path).unwrap();
            let again = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(again.unchanged, 1);
            assert_eq!(again.verified_releases, 1);
            assert_eq!(again.repaired, 0);
            assert_eq!(repo.head().unwrap().target().unwrap(), head);
            assert_eq!(crate::archive_mutation_epoch(), before);
            assert_eq!(fs::read(&epoch_path).unwrap(), token);

            // A later pass must still promote its verification fence when
            // the working artifact disappears underneath the same HEAD.
            fs::rename(&path, path.with_extension("held")).unwrap();
            let restored = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!((restored.repaired, restored.verified_releases), (1, 0));
            assert_eq!(read_artifact(&path).unwrap().unwrap().value, value);
            assert!(crate::archive_mutation_epoch() > before);
            assert_ne!(fs::read(&epoch_path).unwrap(), token);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let rows = conn
                .query_sync(
                    "SELECT released_ts FROM file_reservations WHERE id=401",
                    &[],
                )
                .unwrap();
            assert_eq!(
                rows[0].get_as::<Option<i64>>(0).unwrap(),
                None,
                "repair does not rewrite mailbox rows"
            );
        });
    }

    #[test]
    fn foreign_generation_and_conflicting_identity_remain_byte_identical() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (foreign, foreign_bytes) = seed_artifact(config, &source, "0011", false);
            let (current, conflict_bytes) = seed_artifact(config, &source, "aabb", true);
            let mut cursor = ReservationReconcileCursor::default();
            let report = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(report.deferred, 1);
            assert_eq!(report.repaired, 0);
            assert_eq!(report.verified_releases, 0);
            assert_eq!(fs::read(&foreign).unwrap(), foreign_bytes);
            assert_eq!(fs::read(&current).unwrap(), conflict_bytes);
            fs::rename(&current, current.with_extension("held")).unwrap();
            let repaired = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(repaired.repaired, 1);
            assert_eq!(fs::read(&foreign).unwrap(), foreign_bytes);
            assert_eq!(
                read_artifact(&current).unwrap().unwrap().value["released_ts"],
                source.artifact["released_ts"]
            );
        });
    }

    #[test]
    fn changed_source_generation_cannot_publish_a_captured_release() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, before) = seed_artifact(config, &source, "aabb", false);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE db_identity SET generation_id='ccdd' WHERE singleton=0")
                .unwrap();
            drop(conn);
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
                .unwrap_err()
                .to_string()
                .contains("source/generation changed")
            );
            assert_eq!(fs::read(path).unwrap(), before);
        });
    }

    #[test]
    fn malformed_generation_metadata_is_preserved_byte_for_byte() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, _) = seed_artifact(config, &source, "aabb", false);
            for generation in [
                Value::Null,
                json!(7),
                json!(true),
                json!(""),
                json!("not-hex"),
            ] {
                let mut artifact = source.artifact.clone();
                artifact["db_generation"] = generation;
                artifact["released_ts"] = Value::Null;
                let before = serde_json::to_vec_pretty(&artifact).unwrap();
                fs::write(&path, &before).unwrap();
                let report = reconcile_reservation_releases(
                    cx,
                    pool,
                    config,
                    &mut ReservationReconcileCursor::default(),
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!(report.repaired, 0);
                assert_eq!(report.deferred, 1);
                assert_eq!(fs::read(&path).unwrap(), before);
            }
        });
    }

    #[test]
    fn present_empty_source_generation_cannot_authorize_legacy_repair() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let (path, before) = seed_artifact(config, &source, "aabb", false);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE db_identity SET generation_id='' WHERE singleton=0")
                .unwrap();
            drop(conn);
            let report = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut ReservationReconcileCursor::default(),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(report.repaired, 0);
            assert_eq!(report.deferred, 1);
            assert_eq!(fs::read(&path).unwrap(), before);
            assert!(!path.parent().unwrap().join("id-401.json").exists());
        });
    }

    #[test]
    fn cancellation_and_readonly_sources_do_not_authorize_repair() {
        fixture(|cx, pool, config| {
            let mut cursor = ReservationReconcileCursor::default();
            let stopped = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(true),
            )
            .unwrap();
            assert!(stopped.interrupted);
            assert_eq!(stopped.scanned, 0);
            let readonly = DbPool::new_query_only(&mcp_agent_mail_db::DbPoolConfig {
                database_url: config.database_url.clone(),
                storage_root: Some(config.storage_root.clone()),
                min_connections: 1,
                max_connections: 1,
                ..Default::default()
            })
            .unwrap();
            assert!(
                reconcile_reservation_releases(
                    cx,
                    &readonly,
                    config,
                    &mut cursor,
                    &AtomicBool::new(false)
                )
                .unwrap_err()
                .contains("query-only")
            );
            assert!(
                !config
                    .storage_root
                    .join("projects/project/file_reservations")
                    .exists()
            );
        });
    }

    #[test]
    fn terminal_timestamp_conflicts_and_malformed_release_metadata_are_preserved() {
        fixture(|cx, pool, _| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            for released in [
                json!("nonsense"),
                json!(true),
                json!(4000000),
                json!(-1),
                json!("1969-12-31T23:59:59Z"),
            ] {
                let mut artifact = source.artifact.clone();
                artifact["released_ts"] = released;
                assert!(validate_artifact(&source, &artifact).is_err());
            }
            for released in [Value::Null, json!(0), json!("none"), json!("0")] {
                let mut artifact = source.artifact.clone();
                artifact["released_ts"] = released;
                validate_artifact(&source, &artifact).unwrap();
            }
        });
    }

    #[test]
    fn unexpired_releases_receive_priority_without_starving_old_history() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..442 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'old/{id}.rs', 1, 'history', 1000000, 9000000, 5000000)")).unwrap();
            }
            let future = mcp_agent_mail_db::now_micros() + 86_400_000_000;
            for id in 900..904 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'recent/{id}.rs', 1, 'priority', 1000000, {future}, 5000000)")).unwrap();
            }
            drop(conn);
            let mut recent = Vec::new();
            for id in 900..904 {
                let source = read_source(cx, pool, id).unwrap().unwrap();
                recent.push(seed_artifact(config, &source, "aabb", false).0);
            }
            let report = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut ReservationReconcileCursor::default(),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(report.repaired, 4, "{report:?}");
            assert_eq!(report.deferred, 0, "{report:?}");
            assert!(report.scanned <= usize::try_from(IDS_PER_BATCH).unwrap());
            for (index, path) in recent.iter().enumerate() {
                let value = read_artifact(path).unwrap().unwrap().value;
                assert_eq!(
                    value["released_ts"].is_null(),
                    index >= 2,
                    "two priority repairs reserve progress for history"
                );
            }
            for id in [401, 402] {
                let path = config
                    .storage_root
                    .join("projects/project/file_reservations")
                    .join(reservation_artifact_filename(Some("aabb"), id));
                assert!(read_artifact(&path).unwrap().unwrap().value["released_ts"].is_string());
            }
        });
    }

    #[test]
    fn history_advances_a_bounded_id_window_through_active_rows() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 1..41 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'active/{id}.rs', 1, 'unchanged', 1000000, 9000000, NULL)")).unwrap();
            }
            drop(conn);
            let mut cursor = ReservationReconcileCursor::default();
            let first = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(first.scanned, 32);
            assert_eq!(first.unchanged, 32);
            assert_eq!(first.verified_releases, 0);
            assert_eq!(first.repaired, 0);
            assert_eq!(cursor.history.after, 32);
            assert!(
                !config
                    .storage_root
                    .join("projects/project/file_reservations")
                    .exists()
            );
            let second = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(second.scanned, 9);
            assert_eq!(second.unchanged, 8);
            assert_eq!(second.repaired, 1);
            assert_eq!(second.deferred, 0);
            assert!(
                cursor.history.ceiling.is_none(),
                "finite history round ends"
            );
        });
    }

    #[test]
    fn failed_git_publications_consume_the_repair_attempt_budget() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 402..410 {
                conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES({id}, 71, 81, 'failed/{id}.rs', 1, 'retry', 1000000, 9000000, 5000000)")).unwrap();
            }
            drop(conn);
            let archive = crate::ensure_archive(config, "project").unwrap();
            let mut invalid_signature = config.clone();
            invalid_signature.git_author_name = "invalid\0author".into();
            let mut cursor = ReservationReconcileCursor::default();
            let failed = reconcile_reservation_releases(
                cx,
                pool,
                &invalid_signature,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(failed.attempted, 4, "{failed:?}");
            assert_eq!(failed.repaired, 0);
            assert_eq!(failed.deferred, 4);
            assert!(failed.budget_exhausted);
            for id in 401..410 {
                let path = archive
                    .root
                    .join("file_reservations")
                    .join(reservation_artifact_filename(Some("aabb"), id));
                assert_eq!(
                    path.exists(),
                    id < 405,
                    "failed commits must still consume write budget"
                );
            }
            // Failure advances the finite round; a later healthy round can
            // commit the already materialized releases as well as the rest.
            let mut recovered = 0;
            for _ in 0..4 {
                recovered += reconcile_reservation_releases(
                    cx,
                    pool,
                    config,
                    &mut cursor,
                    &AtomicBool::new(false),
                )
                .unwrap()
                .repaired;
            }
            assert_eq!(recovered, 9);
        });
    }

    fn captured_row(cx: &Cx, pool: &DbPool, id: i64) -> FileReservationRow {
        outcome(block_on(
            mcp_agent_mail_db::queries::get_reservations_by_ids(cx, pool, &[id]),
        ))
        .unwrap()
        .into_iter()
        .next()
        .expect("fixture reservation")
    }

    #[test]
    fn terminal_repair_uses_a_newer_revision_after_an_unpublished_intent_change() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET \"exclusive\"=0, reason='observing', revision=1 WHERE id=401",
            )
            .unwrap();
            drop(conn);
            let original = read_source(cx, pool, 401).unwrap().unwrap();
            let captured = captured_row(cx, pool, 401);
            let (path, before) = seed_artifact(config, &original, "aabb", false);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET \"exclusive\"=1, reason='editing', revision=2 WHERE id=401",
            )
            .unwrap();
            drop(conn);
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            assert_eq!(
                source.artifact["expires_ts"],
                original.artifact["expires_ts"]
            );
            assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap());
            let repaired = read_artifact(&path).unwrap().unwrap();
            assert_ne!(repaired.bytes, before);
            assert_eq!(repaired.value["revision"], 2);
            assert_eq!(repaired.value["exclusive"], true);
            assert_eq!(repaired.value["reason"], "editing");
            assert_eq!(
                repaired.value["released_ts"],
                source.artifact["released_ts"]
            );
            assert_eq!(repaired.value["operator_note"], "preserve this note");
            let archive = crate::ensure_archive(config, &source.project_slug).unwrap();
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
            let head = repo.head().unwrap().target();
            assert!(!reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap());
            assert_eq!(repo.head().unwrap().target(), head);
            let mut delayed = original.artifact;
            delayed.as_object_mut().unwrap().remove("released_ts");
            assert!(crate::write_file_reservation_record(&archive, config, &delayed).is_err());
            assert_eq!(fs::read(path).unwrap(), repaired.bytes);
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
        });
    }

    #[test]
    fn terminal_repair_preserves_the_highest_surviving_mutable_revision() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE file_reservations SET revision=1 WHERE id=401")
                .unwrap();
            drop(conn);
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let captured = captured_row(cx, pool, 401);
            let (path, _) = seed_artifact(config, &source, "aabb", false);
            let archive = crate::ensure_archive(config, &source.project_slug).unwrap();
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap();
            let mut newest = read_artifact(&path).unwrap().unwrap().value;
            newest["revision"] = json!(3);
            newest["exclusive"] = json!(false);
            newest["reason"] = json!("newest shared intent");
            newest["expires_ts"] = json!(mcp_agent_mail_db::micros_to_iso(10_000_000));
            fs::write(&path, serde_json::to_vec_pretty(&newest).unwrap()).unwrap();
            crate::commit_paths_with_retry(
                &archive.repo_root,
                config,
                "fixture: latest reservation revision",
                &[&relative],
            )
            .unwrap();
            // The working copy is older than HEAD. Terminal authority must
            // not destroy the newer intent that survives only in Git.
            let mut intermediate = newest.clone();
            intermediate["revision"] = json!(2);
            intermediate["exclusive"] = json!(true);
            intermediate["reason"] = json!("intermediate exclusive intent");
            intermediate["expires_ts"] = source.artifact["expires_ts"].clone();
            fs::write(&path, serde_json::to_vec_pretty(&intermediate).unwrap()).unwrap();
            assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap());
            let repaired = read_artifact(&path).unwrap().unwrap();
            let mut expected = newest;
            expected["released_ts"] = source.artifact["released_ts"].clone();
            assert_eq!(repaired.value, expected);
            let repo = Repository::open(&archive.repo_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            assert_eq!(
                committed_artifact(&repo, Some(&tree), &relative)
                    .unwrap()
                    .unwrap()
                    .bytes,
                repaired.bytes,
            );
            assert!(!reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap());
            let mut active = expected;
            active.as_object_mut().unwrap().remove("released_ts");
            active["revision"] = json!(4);
            assert!(crate::write_file_reservation_record(&archive, config, &active).is_err());
            assert_eq!(fs::read(path).unwrap(), repaired.bytes);
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
        });
    }

    #[test]
    fn terminal_repair_preserves_conflicting_or_malformed_revision_evidence() {
        if isolated_admission_test() {
            return;
        }
        for (field, replacement) in [
            ("exclusive", json!(false)),
            ("reason", json!("unproven intent")),
            (
                "expires_ts",
                json!(mcp_agent_mail_db::micros_to_iso(10_000_000)),
            ),
            ("revision", json!(-1)),
            ("revision", json!("2")),
            ("revision", Value::Null),
        ] {
            fixture(|cx, pool, config| {
                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                conn.execute_raw("UPDATE file_reservations SET revision=2 WHERE id=401")
                    .unwrap();
                drop(conn);
                let source = read_source(cx, pool, 401).unwrap().unwrap();
                let captured = captured_row(cx, pool, 401);
                let (path, _) = seed_artifact(config, &source, "aabb", false);
                let mut conflicting = read_artifact(&path).unwrap().unwrap().value;
                conflicting[field] = replacement.clone();
                let bytes = serde_json::to_vec_pretty(&conflicting).unwrap();
                fs::write(&path, &bytes).unwrap();
                let repo = Repository::open(&config.storage_root).unwrap();
                let head = repo.head().ok().and_then(|head| head.target());
                assert!(
                    reconcile_released_reservation(cx, pool, config, &captured, "aabb").is_err()
                );
                assert_eq!(fs::read(path).unwrap(), bytes, "{field}={replacement}");
                assert_eq!(repo.head().ok().and_then(|head| head.target()), head);
                assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
            });
        }
    }

    #[test]
    fn mailbox_scale_targeted_release_queries_remain_bounded_and_idempotent() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            super::super::tests::seed_reservation_history(&conn, 71, 81, 401);
            conn.execute_raw(
                "INSERT INTO file_reservation_releases(reservation_id, released_ts) \
                 VALUES(9482, 6000000)",
            )
            .unwrap();
            drop(conn);
            let captured = captured_row(cx, pool, 9482);
            let path = config
                .storage_root
                .join("projects/project/file_reservations/id-9482-gaabb.json");
            for round in 0..2 {
                super::super::tests::reset_reservation_source_queries();
                let started = std::time::Instant::now();
                let repaired =
                    reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap();
                let queries = super::super::tests::reservation_source_queries();
                assert_eq!(repaired, round == 0);
                assert_eq!(queries, if round == 0 { 3 } else { 2 });
                let artifact = read_artifact(&path).unwrap().unwrap();
                assert_eq!(timestamp(&artifact.value["released_ts"]), Some(6_000_000));
                let repo = Repository::open(&config.storage_root).unwrap();
                let tree = head_tree(&repo).unwrap().unwrap();
                let committed = committed_artifact(
                    &repo,
                    Some(&tree),
                    "projects/project/file_reservations/id-9482-gaabb.json",
                )
                .unwrap()
                .unwrap();
                assert_eq!(committed.bytes, artifact.bytes);
                eprintln!(
                    "GH354 release round={round} reservations=9482 source_queries={queries} \
                     repaired={repaired} wall_us={}",
                    started.elapsed().as_micros()
                );
            }
        });
    }

    #[test]
    fn targeted_release_preserves_reused_aliases_and_commits_only_stable_identity() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let captured = captured_row(cx, pool, 401);
            let (stable, _) = seed_artifact(config, &source, "aabb", false);
            let (foreign, foreign_bytes) = seed_artifact(config, &source, "0011", false);
            let directory = stable.parent().unwrap();
            let digest = hex::encode(Sha1::digest(b"src/*.rs"));
            let alias = directory.join(format!("{digest}.json"));
            let legacy = directory.join("id-401.json");
            let mut newer = source.artifact.clone();
            let created = mcp_agent_mail_db::now_micros();
            let expires = created + 3_600_000_000;
            newer["id"] = json!(402);
            newer["created_ts"] = json!(mcp_agent_mail_db::micros_to_iso(created));
            newer["expires_ts"] = json!(mcp_agent_mail_db::micros_to_iso(expires));
            newer["released_ts"] = Value::Null;
            let newer_bytes = serde_json::to_vec_pretty(&newer).unwrap();
            fs::write(&alias, &newer_bytes).unwrap();
            fs::write(&legacy, &foreign_bytes).unwrap();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(&format!("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES(402, 71, 81, 'src/*.rs', 1, 'new lease', {created}, {expires}, NULL)")).unwrap();
            drop(conn);

            assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap());
            let artifact = read_artifact(&stable).unwrap().unwrap();
            assert_eq!(
                artifact.value["released_ts"],
                source.artifact["released_ts"]
            );
            assert_eq!(artifact.value["operator_note"], "preserve this note");
            assert_eq!(fs::read(&alias).unwrap(), newer_bytes);
            assert_eq!(fs::read(&legacy).unwrap(), foreign_bytes);
            assert_eq!(fs::read(&foreign).unwrap(), foreign_bytes);
            assert_eq!(captured_row(cx, pool, 402).released_ts, None);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            let hot = conn
                .query_sync(
                    "SELECT released_ts FROM file_reservations WHERE id=401",
                    &[],
                )
                .unwrap();
            assert_eq!(hot[0].get_as::<Option<i64>>(0).unwrap(), None);
            drop(conn);

            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            let tree = head.tree().unwrap();
            let parent_tree = head.parent(0).unwrap().tree().unwrap();
            let diff = repo
                .diff_tree_to_tree(Some(&parent_tree), Some(&tree), None)
                .unwrap();
            let changed: Vec<_> = diff
                .deltas()
                .map(|delta| delta.new_file().path().unwrap().to_path_buf())
                .collect();
            assert_eq!(
                changed,
                vec![PathBuf::from(
                    "projects/project/file_reservations/id-401-gaabb.json"
                )]
            );
            assert!(!reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap());
            assert_eq!(repo.head().unwrap().target(), Some(head.id()));
        });
    }

    #[test]
    fn targeted_release_rejects_missing_generation_and_recycled_identity() {
        fixture(|cx, pool, config| {
            let captured = captured_row(cx, pool, 401);
            for generation in ["", "ccdd", "not-a-generation"] {
                assert!(
                    reconcile_released_reservation(cx, pool, config, &captured, generation)
                        .is_err()
                );
            }
            for field in 0..5 {
                let mut changed = captured.clone();
                match field {
                    0 => changed.project_id += 1,
                    1 => changed.agent_id += 1,
                    2 => changed.created_ts += 1,
                    3 => changed.path_pattern = "different/*.rs".into(),
                    _ => changed.exclusive = 0,
                }
                assert!(
                    reconcile_released_reservation(cx, pool, config, &changed, "aabb").is_err()
                );
            }
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE db_identity SET generation_id='ccdd' WHERE singleton=0")
                .unwrap();
            drop(conn);
            assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").is_err());
            assert!(!config.storage_root.join("projects").exists());
        });
    }

    #[test]
    fn targeted_release_requires_live_release_even_with_a_captured_terminal_row() {
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES(402, 71, 81, 'active.rs', 1, 'active', 1000000, 9000000, NULL)").unwrap();
            drop(conn);
            let mut captured = captured_row(cx, pool, 402);
            captured.released_ts = Some(5_000_000);
            assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").is_err());
            assert_eq!(captured_row(cx, pool, 402).released_ts, None);
            assert!(!config.storage_root.join("projects").exists());
        });
    }

    #[test]
    fn targeted_release_preserves_conflicting_stable_evidence() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let captured = captured_row(cx, pool, 401);
            let (stable, before) = seed_artifact(config, &source, "aabb", true);
            assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").is_err());
            assert_eq!(fs::read(&stable).unwrap(), before);
            let mut foreign = source.artifact.clone();
            foreign["db_generation"] = json!("ccdd");
            let before = serde_json::to_vec_pretty(&foreign).unwrap();
            fs::write(&stable, &before).unwrap();
            assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").is_err());
            assert_eq!(fs::read(&stable).unwrap(), before);
        });
    }

    #[test]
    fn targeted_release_retry_reads_current_metadata_after_git_failure() {
        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let captured = captured_row(cx, pool, 401);
            let (stable, _) = seed_artifact(config, &source, "aabb", false);
            let mut bad_signature = config.clone();
            bad_signature.git_author_name = "invalid\0author".into();
            assert!(
                reconcile_released_reservation(cx, pool, &bad_signature, &captured, "aabb")
                    .is_err()
            );
            assert_eq!(
                read_artifact(&stable).unwrap().unwrap().value["released_ts"],
                source.artifact["released_ts"]
            );
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET reason='current database metadata' WHERE id=401",
            )
            .unwrap();
            drop(conn);
            assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap());
            let artifact = read_artifact(&stable).unwrap().unwrap();
            assert_eq!(artifact.value["reason"], "current database metadata");
            assert_eq!(artifact.value["operator_note"], "preserve this note");
            let repo = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            let relative = "projects/project/file_reservations/id-401-gaabb.json";
            assert_eq!(
                committed_artifact(&repo, Some(&tree), relative)
                    .unwrap()
                    .unwrap()
                    .bytes,
                artifact.bytes
            );
        });
    }

    #[test]
    fn targeted_release_refuses_readonly_or_mismatched_sources() {
        fixture(|cx, pool, config| {
            let captured = captured_row(cx, pool, 401);
            let readonly = DbPool::new_query_only(&mcp_agent_mail_db::DbPoolConfig {
                database_url: config.database_url.clone(),
                storage_root: Some(config.storage_root.clone()),
                min_connections: 1,
                max_connections: 1,
                ..Default::default()
            })
            .unwrap();
            assert!(
                reconcile_released_reservation(cx, &readonly, config, &captured, "aabb")
                    .unwrap_err()
                    .contains("query-only")
            );
            let mut different_root = config.clone();
            different_root.storage_root = config.storage_root.join("different");
            fs::create_dir_all(&different_root.storage_root).unwrap();
            assert!(
                reconcile_released_reservation(cx, pool, &different_root, &captured, "aabb")
                    .is_err()
            );
            assert!(!config.storage_root.join("projects").exists());
        });
    }

    pub(super) fn isolated_admission_test() -> bool {
        const CHILD: &str = "AM_TEST_RESERVATION_ADMISSION_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named libtest thread");
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name)
            .output()
            .expect("run isolated reservation admission test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "isolated {name} failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        true
    }

    fn exercise_closed_admission(parent_writer: bool) {
        use mcp_agent_mail_db::write_barrier::{
            DrainOutcome, acquire_promotion_barrier_draining, active_writer_count,
            begin_write_activity, try_acquire_promotion_barrier_if_idle,
        };
        use std::time::Duration;

        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let captured = captured_row(cx, pool, 401);
            let (stable, before) = seed_artifact(config, &source, "aabb", false);
            crate::flush_async_commits();
            let repo = Repository::open(&config.storage_root).unwrap();
            let head_before = repo.head().unwrap().target();
            let parent = parent_writer.then(begin_write_activity);
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let recovery = std::thread::spawn(move || {
                let owner = if parent_writer {
                    let (owner, result) = acquire_promotion_barrier_draining(Duration::ZERO);
                    assert!(matches!(
                        result,
                        DrainOutcome::TimedOut {
                            remaining_writers: 1
                        }
                    ));
                    owner
                } else {
                    try_acquire_promotion_barrier_if_idle().expect("idle promotion")
                };
                ready_tx.send(()).unwrap();
                // Cleanup bound only: the assertions require explicit release
                // after repair returns, not expiry of this timeout.
                let released = release_rx.recv_timeout(Duration::from_secs(20));
                drop(owner);
                released
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut cursor = ReservationReconcileCursor {
                source_identity: "retained-round".to_string(),
                priority: ScanPosition {
                    after: 9,
                    ceiling: Some(99),
                },
                history: ScanPosition {
                    after: 7,
                    ceiling: Some(401),
                },
                ..Default::default()
            };
            let targeted = reconcile_released_reservation(cx, pool, config, &captured, "aabb");
            let historical = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            );
            let held_writers = active_writer_count();
            let bytes_before_release = fs::read(&stable).unwrap();
            let head_before_release = repo.head().unwrap().target();
            drop(parent);
            let _ = release_tx.send(());
            let explicitly_released = recovery.join().unwrap();
            assert!(
                explicitly_released.is_ok(),
                "repair waited for the promotion owner's cleanup timeout"
            );
            assert!(targeted.unwrap_err().contains("admission contention"));
            assert!(historical.unwrap_err().contains("admission contention"));
            assert_eq!(held_writers, usize::from(parent_writer));
            assert_eq!(active_writer_count(), 0);
            assert_eq!(bytes_before_release, before);
            assert_eq!(head_before_release, head_before);
            assert_eq!(cursor.source_identity, "retained-round");
            assert_eq!(
                (cursor.priority.after, cursor.priority.ceiling),
                (9, Some(99))
            );
            assert_eq!(
                (cursor.history.after, cursor.history.ceiling),
                (7, Some(401))
            );
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);

            // Once admission reopens, the same durable source repairs normally.
            assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap());
            assert_eq!(
                read_artifact(&stable).unwrap().unwrap().value["released_ts"],
                source.artifact["released_ts"]
            );
            let resumed = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(resumed.deferred, 0);
            assert!(resumed.unchanged > 0);
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
        });
    }

    #[test]
    fn reservation_repair_defers_under_promotion_without_mutating_files_or_cursors() {
        if isolated_admission_test() {
            return;
        }
        exercise_closed_admission(false);
    }

    #[test]
    fn nested_release_repair_does_not_wait_on_promotion_draining_its_parent() {
        if isolated_admission_test() {
            return;
        }
        exercise_closed_admission(true);
    }

    #[test]
    fn a_busy_project_defers_without_stranding_other_releases_and_is_revisited() {
        if isolated_admission_test() {
            return;
        }
        fixture(|cx, pool, config| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(72, 'other', '/other', 1)").unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(82, 72, 'GreenStone', 'test', 'test', 1, 1)").unwrap();
            conn.execute_raw("INSERT INTO file_reservations(id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES(501, 72, 82, 'other.rs', 1, 'other release', 1000000, 9000000, NULL)").unwrap();
            conn.execute_raw("INSERT INTO file_reservation_releases(reservation_id, released_ts) VALUES(501, 5000000)").unwrap();
            drop(conn);
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let other_source = read_source(cx, pool, 501).unwrap().unwrap();
            let captured = captured_row(cx, pool, 401);
            let (stable, before) = seed_artifact(config, &source, "aabb", false);
            let (other, _) = seed_artifact(config, &other_source, "aabb", false);
            crate::flush_async_commits();
            let archive = crate::ensure_archive(config, "project").unwrap();
            // This is the actual mutex used by ordinary project writers, not
            // an injected error. Hold it until both repair APIs have returned.
            let process = crate::archive_process_lock(&archive).unwrap();
            let held = process.lock().unwrap();
            let targeted = reconcile_released_reservation(cx, pool, config, &captured, "aabb");
            assert!(targeted.unwrap_err().contains("project lock busy"));
            assert_eq!(fs::read(&stable).unwrap(), before);

            let mut cursor = ReservationReconcileCursor::default();
            let first = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!((first.scanned, first.deferred, first.repaired), (2, 1, 1));
            assert!(cursor.history.ceiling.is_none());
            assert_eq!(fs::read(&stable).unwrap(), before);
            assert!(matches!(
                process.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            assert_eq!(read_source(cx, pool, 401).unwrap().unwrap(), source);
            let other_artifact = read_artifact(&other).unwrap().unwrap();
            assert_eq!(
                other_artifact.value["released_ts"],
                other_source.artifact["released_ts"]
            );
            assert_eq!(other_artifact.value["operator_note"], "preserve this note");
            let repo = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            assert_eq!(
                committed_artifact(
                    &repo,
                    Some(&tree),
                    "projects/other/file_reservations/id-501-gaabb.json"
                )
                .unwrap()
                .unwrap()
                .bytes,
                other_artifact.bytes
            );

            // A deferred repair must re-read its live source, not publish a
            // payload captured before the lock wait or freeze the scan there.
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE file_reservations SET reason='latest reason' WHERE id=401")
                .unwrap();
            drop(conn);
            drop(held);
            let resumed = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(
                (resumed.repaired, resumed.unchanged, resumed.deferred),
                (1, 1, 0)
            );
            let artifact = read_artifact(&stable).unwrap().unwrap();
            assert_eq!(
                artifact.value["released_ts"],
                source.artifact["released_ts"]
            );
            assert_eq!(artifact.value["reason"], "latest reason");
            assert_eq!(artifact.value["operator_note"], "preserve this note");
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
            let rows = conn
                .query_sync(
                    "SELECT released_ts FROM file_reservations WHERE id=401",
                    &[],
                )
                .unwrap();
            assert_eq!(rows[0].get_as::<Option<i64>>(0).unwrap(), None);
            let ledger = conn
                .query_sync(
                    "SELECT released_ts FROM file_reservation_releases WHERE reservation_id=401",
                    &[],
                )
                .unwrap();
            assert_eq!(ledger[0].get_as::<i64>(0).unwrap(), 5_000_000);
            drop(conn);
            crate::flush_async_commits();
        });
    }

    fn exercise_busy_publication_fence(existing_artifact: bool) {
        use mcp_agent_mail_db::write_barrier::{
            active_writer_count, try_acquire_promotion_barrier_if_idle,
        };
        use std::sync::mpsc;
        use std::time::Duration;

        fixture(|cx, pool, config| {
            let source = read_source(cx, pool, 401).unwrap().unwrap();
            let captured = captured_row(cx, pool, 401);
            let stable = config
                .storage_root
                .join("projects/project/file_reservations/id-401-gaabb.json");
            let before = if existing_artifact {
                let (path, bytes) = seed_artifact(config, &source, "aabb", false);
                assert_eq!(path, stable);
                Some(bytes)
            } else {
                assert!(!config.storage_root.join(".git").exists());
                assert!(!config.storage_root.join("projects").exists());
                None
            };
            crate::flush_async_commits();
            let epoch_path = config
                .storage_root
                .join(".git")
                .join(crate::ARCHIVE_EPOCH_FILE_NAME);
            let token_before = fs::read(&epoch_path).ok();
            let epoch_before = crate::archive_mutation_epoch();
            let active_before = crate::archive_mutations_active();
            assert_eq!(active_writer_count(), 0);
            let head = || {
                existing_artifact.then(|| {
                    Repository::open(&config.storage_root)
                        .unwrap()
                        .head()
                        .unwrap()
                        .target()
                        .unwrap()
                })
            };
            let head_before = head();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let owner = std::thread::spawn(move || {
                crate::with_archive_snapshot_publication_fence(|| {
                    ready_tx.send(()).unwrap();
                    // Cleanup only: both repairs must return BEFORE this owner
                    // is explicitly released, never by waiting for its expiry.
                    release_rx.recv_timeout(Duration::from_secs(20))
                })
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let targeted = reconcile_released_reservation(cx, pool, config, &captured, "aabb");
            let mut cursor = ReservationReconcileCursor::default();
            let historical = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            );
            let held_writers = active_writer_count();
            // The real DB promotion gate must be available even though an
            // archive owner remains blocked. Repair cannot retain a DB lease.
            let promotion = try_acquire_promotion_barrier_if_idle();
            let promotion_available = promotion.is_some();
            drop(promotion);
            let owner_still_held = crate::archive_publication_fence_holder().is_some();
            let during = fs::read(&stable).ok();
            let token_during = fs::read(&epoch_path).ok();
            let epoch_during = crate::archive_mutation_epoch();
            let active_during = crate::archive_mutations_active();
            let initialized_during = config.storage_root.join(".git").exists();
            let projects_during = config.storage_root.join("projects").exists();
            let head_during = head();
            let source_during = read_source(cx, pool, 401).unwrap().unwrap();
            let _ = release_tx.send(());
            let explicitly_released = owner.join().unwrap();
            assert!(
                explicitly_released.is_ok(),
                "repair waited for fence-owner expiry"
            );
            assert!(
                owner_still_held,
                "admission did not return while the fence was held"
            );
            assert!(targeted.unwrap_err().contains("publication fence busy"));
            let report = historical.unwrap();
            assert_eq!(
                (
                    report.scanned,
                    report.deferred,
                    report.repaired,
                    report.attempted
                ),
                (1, 1, 0, 0)
            );
            assert!(
                cursor.history.ceiling.is_none(),
                "deferred finite round advanced"
            );
            assert_eq!(held_writers, 0);
            assert!(
                promotion_available,
                "archive contention retained a database writer"
            );
            assert_eq!(during, before);
            assert_eq!(token_during, token_before);
            assert_eq!(epoch_during, epoch_before);
            assert_eq!(active_during, active_before);
            assert_eq!(initialized_during, existing_artifact);
            assert_eq!(projects_during, existing_artifact);
            assert_eq!(head_during, head_before);
            assert_eq!(source_during, source);

            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE file_reservations SET reason='after fence reopens' WHERE id=401",
            )
            .unwrap();
            drop(conn);
            let resumed = reconcile_reservation_releases(
                cx,
                pool,
                config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!((resumed.repaired, resumed.deferred), (1, 0));
            let artifact = read_artifact(&stable).unwrap().unwrap();
            assert_eq!(artifact.value["reason"], "after fence reopens");
            assert_eq!(
                artifact.value["released_ts"],
                source.artifact["released_ts"]
            );
            assert_eq!(artifact.value["db_generation"], "aabb");
            if existing_artifact {
                assert_eq!(artifact.value["operator_note"], "preserve this note");
            }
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
            let hot = conn
                .query_sync(
                    "SELECT released_ts FROM file_reservations WHERE id=401",
                    &[],
                )
                .unwrap();
            let ledger = conn
                .query_sync(
                    "SELECT released_ts FROM file_reservation_releases WHERE reservation_id=401",
                    &[],
                )
                .unwrap();
            assert_eq!(hot[0].get_as::<Option<i64>>(0).unwrap(), None);
            assert_eq!(ledger[0].get_as::<i64>(0).unwrap(), 5_000_000);
            drop(conn);
            crate::flush_async_commits();
        });
    }

    #[test]
    fn busy_publication_fence_preserves_archive_evidence_and_releases_database_admission() {
        exercise_busy_publication_fence(true);
    }

    #[test]
    fn busy_publication_fence_cannot_initialize_a_missing_archive_before_admission() {
        exercise_busy_publication_fence(false);
    }
}
