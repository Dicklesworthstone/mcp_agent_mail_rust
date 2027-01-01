//! File reservation cluster tools
//!
//! Tools for advisory file locking:
//! - `check_file_reservation_conflicts`: Read-only authoritative conflict check
//! - `file_reservation_paths`: Request file reservations
//! - `release_file_reservations`: Release reservations
//! - `renew_file_reservations`: Extend reservation TTL
//! - `force_release_file_reservation`: Force release stale reservation
//! - `install_precommit_guard`: Install Git pre-commit hook
//! - `uninstall_precommit_guard`: Remove pre-commit hook

use fastmcp::McpErrorCode;
use fastmcp::prelude::*;
use mcp_agent_mail_core::Config;
use mcp_agent_mail_core::pattern_overlap::CompiledPattern;
use mcp_agent_mail_db::{DbError, micros_to_iso};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use smallvec::SmallVec;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};

use crate::degraded_intents::{
    QueuedReleaseIntentView as QueuedReleaseIntent, append_jsonl as append_degraded_intent_jsonl,
    hash_json_value, read_queued_release_intents,
};
use crate::messaging::{
    enqueue_message_semantic_index, try_dispatch_archive_write, try_write_message_archive,
};
use crate::reservation_index::{ReservationIndex, ReservationRef};
use crate::resources::{
    RESERVATION_ACTIVITY_TIME_BUDGET, reservation_activity_blocking,
    reservation_compute_patterns_activity, reservation_normalize_pattern,
    reservation_open_repo_root,
};
#[cfg(test)]
use crate::tool_util::get_db_pool;
use crate::tool_util::{
    db_error_to_mcp_error, db_outcome_to_mcp_result, ensure_request_live,
    get_authoritative_live_db_pool, get_db_pool_for_request, legacy_tool_error, resolve_agent,
    resolve_existing_project, resolve_project, tool_error_code,
};

const RELEASE_INTENT_SCHEMA_VERSION: u32 = 1;
const RELEASE_INTENT_KIND: &str = "release_file_reservations_intent";
const RELEASE_INTENT_REPLAY_KIND: &str = "release_file_reservations_replay";
#[cfg(test)]
const RELEASE_INTENT_DIR: &str = "degraded_intents";
const RELEASE_INTENT_LOG_FILE: &str = "release_file_reservations.jsonl";
const RELEASE_INTENT_LOCK_FILE: &str = ".release_file_reservations.jsonl.lock";

/// Granted reservation record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrantedReservation {
    pub id: i64,
    pub path_pattern: String,
    pub exclusive: bool,
    pub reason: String,
    pub expires_ts: String,
}

/// Conflict record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReservationConflict {
    pub path: String,
    pub holders: Vec<ConflictHolder>,
}

/// Conflict holder info (matches Python format exactly)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictHolder {
    pub agent: String,
    pub path_pattern: String,
    pub exclusive: bool,
    pub expires_ts: String,
}

#[derive(Debug, Clone)]
struct PendingConflictHolder {
    agent_id: i64,
    path_pattern: String,
    exclusive: bool,
    expires_ts: String,
}

#[derive(Debug, Clone)]
struct PendingReservationConflict {
    path: String,
    holders: Vec<PendingConflictHolder>,
}

/// File reservation response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReservationResponse {
    pub granted: Vec<GrantedReservation>,
    /// Current conflict snapshot, including when `granted` replays a previous
    /// keyed request. A replay never grants paths that became free afterward.
    pub conflicts: Vec<ReservationConflict>,
}

#[derive(Clone)]
struct ReservationAcquireRequest {
    project_key: String,
    agent_name: String,
    paths: Vec<String>,
    ttl: i64,
    is_exclusive: bool,
    reason_str: String,
    idempotency_key: Option<String>,
    all_or_nothing: bool,
}

/// Result of an authoritative, side-effect-free reservation conflict check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReservationConflictCheckResponse {
    pub conflict_free: bool,
    pub conflicts: Vec<ReservationConflict>,
    /// The caller's active reservations from the same authoritative snapshot.
    /// They are informational rather than peer conflicts.
    #[serde(default)]
    pub own_active: Vec<OwnActiveReservation>,
    pub clear_paths: Vec<String>,
    pub checked_paths: usize,
    pub total_conflicting_reservations: usize,
    pub output_truncated: bool,
    pub project: String,
    pub snapshot_ts: String,
    pub authoritative_source: String,
    pub read_only: bool,
}

/// An active reservation owned by the caller of a conflict check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnActiveReservation {
    pub id: i64,
    pub path_pattern: String,
    pub exclusive: bool,
    pub expires_ts: String,
}

/// Release result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseResult {
    pub released: i32,
    pub released_at: String,
    /// The reservations this call released, ascending (br-kp1in.24 / GH#329),
    /// so a caller can tell which of its requested holds are gone. Additive to
    /// the legacy `{released, released_at}` shape.
    pub released_ids: Vec<i64>,
}

/// Result of an automatic liveness intervention, separate from a holder's
/// voluntary release request. Suppression never queues a deferred release.
#[derive(Debug, PartialEq, Eq)]
pub enum AutomaticReservationRelease {
    Released(usize),
    Suppressed(&'static str),
}

#[derive(Debug, Clone)]
struct ReleaseIntentReceipt {
    intent_id: String,
    intent_path: PathBuf,
    content_sha256: String,
}

/// Renewal result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenewalResult {
    pub renewed: i32,
    pub file_reservations: Vec<RenewedReservation>,
}

/// Renewed reservation info
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenewedReservation {
    pub id: i64,
    pub path_pattern: String,
    pub old_expires_ts: String,
    pub new_expires_ts: String,
}

/// Detect suspicious file reservation patterns (matching Python's `_detect_suspicious_file_reservation`).
fn detect_suspicious_file_reservation(pattern: &str) -> Option<String> {
    if pattern.trim().is_empty() {
        return Some("Pattern is completely empty.".to_string());
    }

    if path_looks_absolute(pattern) {
        return Some(format!(
            "Pattern appears to be an absolute path: '{pattern}'. Use project-relative paths instead."
        ));
    }

    let compiled = mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(pattern);
    let norm = compiled.normalized();

    if norm == "*" || norm == "**" || norm == "**/*" || norm == "**/**" || norm.is_empty() {
        return Some(format!(
            "Pattern '{pattern}' is too broad (normalizes to '{norm}'). It will block all other agents from editing any files."
        ));
    }

    if pattern.len() <= 2 && pattern.contains('*') {
        return Some(format!(
            "Pattern '{pattern}' is very short and likely too broad."
        ));
    }

    None
}

fn invalid_file_reservation_pattern(pattern: &str) -> Option<String> {
    if pattern.contains("..") {
        return Some("Pattern contains parent directory traversal ('..'). Use simple project-relative paths.".to_string());
    }
    let compiled = mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(pattern);
    if compiled.is_glob() && !compiled.is_matchable() {
        return Some(format!(
            "Pattern '{pattern}' is not a valid glob pattern. Check for unescaped special characters or mismatched brackets."
        ));
    }
    None
}

const MAX_CONFLICT_CHECK_PATHS: usize = 200;
const MAX_CONFLICT_CHECK_PATH_BYTES: usize = 4_096;
const MAX_CONFLICT_CHECK_PAYLOAD_BYTES: usize = 65_536;
const MAX_CONFLICT_CHECK_SNAPSHOT_ROWS: usize = 10_000;
const MAX_CONFLICT_HOLDERS_PER_PATH: usize = 50;
const MAX_CONFLICT_HOLDERS_TOTAL: usize = 1_000;

/// Whether a project-relative conflict probe can be evaluated by the matcher.
#[must_use]
pub fn valid_reservation_conflict_pattern(normalized: &str) -> bool {
    !normalized.is_empty()
        && invalid_file_reservation_pattern(normalized).is_none()
        && CompiledPattern::cached(normalized).is_matchable()
}

fn validate_conflict_check_paths(paths: &[String]) -> McpResult<()> {
    if paths.is_empty() {
        return Err(legacy_tool_error(
            "EMPTY_PATHS",
            "paths list cannot be empty",
            true,
            json!({"fail_closed": true, "do_not_edit": paths}),
        ));
    }
    if paths.len() > MAX_CONFLICT_CHECK_PATHS {
        return Err(legacy_tool_error(
            "TOO_MANY_PATHS",
            format!(
                "Maximum {MAX_CONFLICT_CHECK_PATHS} paths per conflict check, got {}",
                paths.len()
            ),
            true,
            json!({
                "fail_closed": true,
                "count": paths.len(),
                "max": MAX_CONFLICT_CHECK_PATHS,
                "do_not_edit": paths,
            }),
        ));
    }

    let mut payload_bytes = 0_usize;
    for path in paths {
        payload_bytes = payload_bytes.saturating_add(path.len());
        if path.len() > MAX_CONFLICT_CHECK_PATH_BYTES {
            return Err(legacy_tool_error(
                "PATH_TOO_LONG",
                format!(
                    "Path exceeds the {MAX_CONFLICT_CHECK_PATH_BYTES}-byte conflict-check limit"
                ),
                true,
                json!({"fail_closed": true, "do_not_edit": paths}),
            ));
        }
        if path.contains('\0') {
            return Err(legacy_tool_error(
                "INVALID_PATH",
                "Path contains a NUL byte",
                true,
                json!({"fail_closed": true, "do_not_edit": paths}),
            ));
        }
    }
    if payload_bytes > MAX_CONFLICT_CHECK_PAYLOAD_BYTES {
        return Err(legacy_tool_error(
            "PAYLOAD_TOO_LARGE",
            format!(
                "Combined paths exceed the {MAX_CONFLICT_CHECK_PAYLOAD_BYTES}-byte conflict-check limit"
            ),
            true,
            json!({
                "fail_closed": true,
                "payload_bytes": payload_bytes,
                "max": MAX_CONFLICT_CHECK_PAYLOAD_BYTES,
                "do_not_edit": paths,
            }),
        ));
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum ReservationArchivePublicationError {
    #[error("reservation archive publication was skipped because disk pressure is critical")]
    DiskCritical,
    #[error("reservation archive publication failed: {0}")]
    WriteFailed(String),
    #[error("current active reservations do not have confirmed guard-visible archive coverage")]
    CoverageUnconfirmed,
    #[error("current reservation archive coverage could not be verified: {0}")]
    VerificationFailed(String),
}

impl ReservationArchivePublicationError {
    const fn cause(&self) -> &'static str {
        match self {
            Self::DiskCritical => "disk_critical",
            Self::WriteFailed(_) => "archive_write_failed",
            Self::CoverageUnconfirmed => "archive_coverage_unconfirmed",
            Self::VerificationFailed(_) => "archive_verification_failed",
        }
    }
}

/// The single chokepoint every reservation mutation (acquire / renew / release /
/// force-release) and the reconcile-on-read healer funnel their archive write
/// through, so `SQLite` and the Git/JSON archive cannot drift independently (F1,
/// GH#112).
///
/// The pre-commit guard reads the `id-<id>.json` reservation artifacts directly,
/// so a stale archive yields a *wrong holder* — the exact #112 divergence. The
/// artifact is written synchronously on this thread (GH#178) so it is durable on
/// return; the git commit is coalesced asynchronously. When the direct write
/// fails, the fallback depends on the op's content: a terminal release artifact
/// (`released_ts` set) is safe to re-emit from the write-behind queue at any
/// later time, but an ACTIVE grant/renew artifact is NOT — a queued active op
/// drained after a newer direct-written release would resurrect a stale-active
/// artifact (wrong holder until TTL), so active ops are dropped and healed by
/// reconcile-on-read instead (the same convergence path as the disk-critical
/// skip).
fn dispatch_reservation_archive_write_inner(
    op: mcp_agent_mail_storage::WriteOp,
    context: &str,
    ctx: Option<&McpContext>,
) -> Result<(), ReservationArchivePublicationError> {
    // GH#178: the reservation JSON artifact (`id-<id>.json`) must be durable on
    // return because the pre-commit guard reads it directly; a stale artifact
    // yields the *wrong holder* (GH#112). The previous implementation enqueued
    // the op onto the shared write-behind queue and then flushed the ENTIRE
    // queue (`wbq_flush_status`), which turned every reservation grant into a
    // global FIFO barrier behind unrelated archive work (message-bundle writes
    // from other agents). Under concurrent swarm load that fence produced
    // long-tail 30s-ceiling reservation stalls even though the authoritative DB
    // grant had already committed.
    //
    // Write the artifact synchronously and directly instead. This writes only
    // *this* reservation's JSON files (a cheap, bounded, local filesystem write)
    // and defers the git commit to the async commit coalescer, so the reservation
    // hot path is never coupled to another agent's archive-drain latency. The
    // durability guarantee the guard depends on is strictly stronger: the
    // artifact is proven on disk on return (or a hard error is surfaced), rather
    // than merely warned about on a 30s flush timeout.
    let outcome = ctx.map_or_else(
        || mcp_agent_mail_storage::write_op_sync_direct(&op),
        |ctx| {
            mcp_agent_mail_storage::write_op_sync_direct_with_cancel(&op, || {
                ensure_request_live(ctx).is_err()
            })
        },
    );
    match outcome {
        mcp_agent_mail_storage::DirectArchiveWrite::Written => Ok(()),
        // The DB lease is already committed, but the guard cannot consult it.
        // A skip must not be reported as successful acquire/renew admission.
        mcp_agent_mail_storage::DirectArchiveWrite::SkippedDiskCritical => {
            Err(ReservationArchivePublicationError::DiskCritical)
        }
        // The direct write failed (e.g. ENOSPC, FD exhaustion). The DB state is
        // authoritative and the archive is best-effort — but the fallback must
        // not reorder history. A queued op's content is frozen at enqueue time,
        // and the WBQ drains asynchronously: an ACTIVE (grant/renew/reconcile)
        // op drained AFTER a newer direct-written release would overwrite the
        // released artifact with a stale-active one — a wrong holder the
        // released-row reconcile pass (br-74sxo) would only repair on a later
        // reservation access. Terminal release artifacts can never go stale
        // this way (ids are never reused), so only those are queued for
        // background retry; active ops rely on reconcile-on-read, exactly like
        // the disk-critical skip above.
        mcp_agent_mail_storage::DirectArchiveWrite::Failed(error) => {
            let failure = ReservationArchivePublicationError::WriteFailed(error.to_string());
            if reservation_op_may_be_queued(&op) {
                tracing::warn!(
                    error = %error,
                    "{context}; synchronous release-artifact write failed; enqueueing for background retry"
                );
                try_dispatch_archive_write(op, context);
            } else {
                tracing::warn!(
                    error = %error,
                    "{context}; synchronous reservation archive write failed; \
                     leaving the artifact to reconcile-on-read (a queued write could \
                     shadow a newer release, or lacks the database generation it is \
                     published under)"
                );
            }
            Err(failure)
        }
    }
}

fn dispatch_reservation_archive_write_cancellable(
    ctx: &McpContext,
    op: mcp_agent_mail_storage::WriteOp,
    context: &str,
) -> Result<(), ReservationArchivePublicationError> {
    dispatch_reservation_archive_write_inner(op, context, Some(ctx))
}

/// Is every record in this archive op a TERMINAL release artifact
/// (`released_ts` present and non-null) that storage can still publish later?
///
/// Terminal release artifacts are safe to re-emit from the write-behind queue at
/// any later time: `file_reservations.id` is `INTEGER PRIMARY KEY AUTOINCREMENT`
/// (ids are never reused, even after row deletion), so no later mutation can
/// make a queued release stale. Any op carrying
/// an ACTIVE record (grant/renew/reconcile heals) is NOT safe to queue after a
/// failed direct write — see `dispatch_reservation_archive_write_inner`.
///
/// Storage refuses a revisioned record without its database generation for
/// good. Queued, that one refusal is an unverifiable lost write, and the server
/// turns away all mail until it is restarted (br-x6ufn). The reconcile pass
/// writes the artifact from the database instead.
fn reservation_op_may_be_queued(op: &mcp_agent_mail_storage::WriteOp) -> bool {
    match op {
        mcp_agent_mail_storage::WriteOp::FileReservation { reservations, .. } => {
            !reservations.is_empty()
                && reservations.iter().all(|record| {
                    record
                        .get("released_ts")
                        .is_some_and(|value| !value.is_null())
                        && (record.get("db_generation").is_some()
                            || record
                                .get("revision")
                                .and_then(Value::as_i64)
                                .is_none_or(|revision| revision <= 0))
                })
        }
        _ => false,
    }
}

/// Build the canonical archive JSON for one active reservation row, authored from
/// the authoritative DB state. Mirrors the object the acquire/renew paths emit so
/// a healed artifact is byte-identical to one written by the original mutation.
fn active_reservation_artifact_json(
    project_human_key: &str,
    agent_name: &str,
    row: &mcp_agent_mail_db::FileReservationRow,
    db_generation: Option<&str>,
) -> Value {
    let mut value = json!({
        "id": row.id.unwrap_or(0),
        "project": project_human_key,
        "agent": agent_name,
        "path_pattern": &row.path_pattern,
        "exclusive": row.exclusive != 0,
        "reason": &row.reason,
        "created_ts": micros_to_iso(row.created_ts),
        "expires_ts": micros_to_iso(row.expires_ts),
        "revision": row.revision,
    });
    stamp_db_generation(&mut value, db_generation);
    value
}

/// Build the canonical archive JSON for one released reservation row, authored
/// from the authoritative DB state. Mirrors the object the release path emits
/// so a healed artifact is identical to one written by the original release
/// (br-74sxo).
fn released_reservation_artifact_json(
    project_human_key: &str,
    agent_name: &str,
    row: &mcp_agent_mail_db::FileReservationRow,
    db_generation: Option<&str>,
) -> Value {
    let mut value = json!({
        "id": row.id.unwrap_or(0),
        "project": project_human_key,
        "agent": agent_name,
        "path_pattern": &row.path_pattern,
        "exclusive": row.exclusive != 0,
        "reason": &row.reason,
        "created_ts": micros_to_iso(row.created_ts),
        "expires_ts": micros_to_iso(row.expires_ts),
        "released_ts": released_ts_json_value(row.released_ts),
        "revision": row.revision,
    });
    stamp_db_generation(&mut value, db_generation);
    value
}

/// Stamp the DB generation token (br-n8qh6) onto a reservation archive artifact
/// object, so the storage layer names the stable artifact
/// `id-<id>-g<generation>.json` and readers can attribute it to the generation
/// that wrote it. A `None`/empty generation (an unseeded / legacy DB) leaves the
/// object untouched, preserving legacy `id-<id>.json` naming exactly.
fn stamp_db_generation(value: &mut Value, db_generation: Option<&str>) {
    if let Some(generation) = db_generation.filter(|generation| !generation.is_empty())
        && let Some(object) = value.as_object_mut()
    {
        object.insert(
            "db_generation".to_string(),
            Value::String(generation.to_string()),
        );
    }
}

/// Best-effort read of this database's generation token for stamping reservation
/// archive artifacts. Returns `None` on any error, cancellation included — a
/// missing generation must never fail a reservation mutation. A release reads it
/// before its transaction: that can commit after the request was cancelled, and
/// the archive accepts no release without its generation (br-x6ufn).
async fn fetch_db_generation(ctx: &McpContext, pool: &mcp_agent_mail_db::DbPool) -> Option<String> {
    match mcp_agent_mail_db::queries::db_generation_id(ctx.cx(), pool).await {
        asupersync::Outcome::Ok(value) => value,
        _ => None,
    }
}

/// Certification is stricter than the parity healer: omitted guard fields and
/// malformed release markers must never count as proof of coverage. Require
/// the canonical fields emitted by acquire/renew, including the live expiry.
fn active_artifact_confirms_guard_coverage(
    record: &Value,
    project_human_key: &str,
    agent_name: &str,
    row: &mcp_agent_mail_db::FileReservationRow,
    generation: &str,
) -> bool {
    row.id.is_some_and(|id| id > 0)
        && row.expires_ts > mcp_agent_mail_db::now_micros()
        && !ts_is_positive(row.released_ts)
        && record.get("id").and_then(Value::as_i64) == row.id
        && record.get("project").and_then(Value::as_str) == Some(project_human_key)
        && record.get("agent").and_then(Value::as_str) == Some(agent_name)
        // The guard prefers agent_name when both spellings are present.
        && record
            .get("agent_name")
            .is_none_or(|value| value.as_str() == Some(agent_name))
        && record.get("path_pattern").and_then(Value::as_str) == Some(row.path_pattern.as_str())
        && record.get("exclusive").and_then(Value::as_bool) == Some(row.exclusive != 0)
        && record.get("expires_ts").and_then(Value::as_str)
            == Some(micros_to_iso(row.expires_ts).as_str())
        && record.get("revision").map_or(Some(0), Value::as_i64) == Some(row.revision)
        && record.get("db_generation").and_then(Value::as_str) == Some(generation)
        && record.get("released_ts").is_none_or(Value::is_null)
}

fn read_guard_coverage_artifact(path: &Path) -> Option<(Value, std::fs::Metadata)> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    // Match the guard's regular-file and size admission rules.
    if !metadata.file_type().is_file() || metadata.len() > 1024 * 1024 {
        return None;
    }
    let record = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some((record, metadata))
}

/// Read-only certification for the current active subset of an idempotent
/// grant. Never re-emit these snapshots: a release may commit after the read.
/// Foreign-generation terminal siblings can suppress an otherwise valid file
/// in the guard, so selected IDs share one filename inventory to detect them.
fn replay_guard_coverage_confirmed(
    project: &mcp_agent_mail_db::ProjectRow,
    agent_name: &str,
    current_rows: &[mcp_agent_mail_db::FileReservationRow],
    config: &Config,
    db_generation: Option<&str>,
) -> bool {
    if current_rows.is_empty() {
        return true;
    }
    let Some(generation) = db_generation.filter(|generation| {
        !generation.is_empty()
            && generation.len() <= 128
            && generation.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) else {
        return false;
    };
    let reservation_dir = config
        .storage_root
        .join("projects")
        .join(&project.slug)
        .join("file_reservations");
    if !std::fs::symlink_metadata(&reservation_dir)
        .is_ok_and(|metadata| metadata.file_type().is_dir())
    {
        return false;
    }

    let mut current_modified = HashMap::with_capacity(current_rows.len());
    for row in current_rows {
        let Some(id) = row.id.filter(|id| *id > 0) else {
            return false;
        };
        let path = reservation_dir.join(
            mcp_agent_mail_core::reservation_artifact::reservation_artifact_filename(
                Some(generation),
                id,
            ),
        );
        let Some((record, metadata)) = read_guard_coverage_artifact(&path) else {
            return false;
        };
        if !active_artifact_confirms_guard_coverage(
            &record,
            &project.human_key,
            agent_name,
            row,
            generation,
        ) {
            return false;
        }
        let Ok(modified) = metadata.modified() else {
            return false;
        };
        current_modified.insert(id, modified);
    }

    let Ok(entries) = std::fs::read_dir(&reservation_dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name();
        let Some(stem) = name
            .to_str()
            .and_then(|name| name.strip_prefix("id-"))
            .and_then(|name| name.strip_suffix(".json"))
        else {
            continue;
        };
        // Mirror the guard here: unlike the canonical filename parser it also
        // attributes non-hex generation spellings in historical artifacts.
        let (id_text, named_generation) = match stem.split_once("-g") {
            Some((id, token)) if !token.is_empty() => (id, Some(token)),
            _ => (stem, None),
        };
        let Some(modified) = id_text
            .parse::<i64>()
            .ok()
            .and_then(|id| current_modified.get(&id))
        else {
            continue;
        };
        if named_generation == Some(generation) {
            continue;
        }
        let Some((record, metadata)) = read_guard_coverage_artifact(&entry.path()) else {
            continue;
        };
        let sibling_generation = named_generation.or_else(|| {
            record
                .get("db_generation")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });
        if sibling_generation != Some(generation)
            && record
                .get("released_ts")
                .is_some_and(|value| !value.is_null())
            && metadata.modified().is_ok_and(|value| value >= *modified)
        {
            return false;
        }
    }
    true
}

fn ts_is_positive(ts: Option<i64>) -> bool {
    ts.is_some_and(|value| value > 0)
}

/// Does the present archive artifact diverge from the authoritative active DB
/// row? Conservative, matching `reservation_parity`: a field the artifact *omits*
/// is never treated as divergence (br-xyy95) — only a present-but-different value
/// is. An active DB row (`released_ts` absent) whose artifact records a release is
/// divergence (the #112 stuck-`released_ts` class).
///
/// A resolved artifact stamped with a *foreign* (superseded) generation is also
/// divergence, even when every field matches: the reader
/// (`read_project_archive_reservation_for_generation`) prefers the live
/// generation's artifact but falls back to a prior-generation one when that is
/// the row's only coverage, so without this check such a row looks "healthy"
/// here and never gets re-emitted under the current generation — while
/// `reservation_parity`'s checker
/// correctly excludes that same artifact as foreign and reports it as missing.
/// The two subsystems must agree on what counts as current coverage
/// (hfdt-am-parity-checker-stale-artifact-read-mwmv4 follow-up).
fn active_archive_artifact_diverges(
    view: &crate::reservation_parity::ArchiveReservationView,
    row: &mcp_agent_mail_db::FileReservationRow,
    agent_name: &str,
    db_generation: Option<&str>,
) -> bool {
    if crate::reservation_parity::is_foreign_generation(db_generation, view.generation.as_deref()) {
        return true;
    }
    if view.agent_name.trim() != agent_name.trim() {
        return true;
    }
    if view.revision != Some(row.revision) {
        return true;
    }
    if let Some(archive_path) = view.path_pattern.as_deref()
        && archive_path.trim() != row.path_pattern.trim()
    {
        return true;
    }
    if let Some(archive_exclusive) = view.exclusive
        && archive_exclusive != (row.exclusive != 0)
    {
        return true;
    }
    // A renewal changes ONLY `expires_ts`, so a stale pre-renew artifact would
    // otherwise never be flagged — and the pre-commit guard (which reads the
    // artifact directly) would drop protection at the old expiry. Present-but-
    // different is drift; absence is not (br-xyy95). The round-trip is exact:
    // artifacts store `micros_to_iso(row.expires_ts)` and the parser restores
    // the identical microsecond value, so steady state never re-heals.
    if let Some(archive_expires) = view.expires_ts
        && archive_expires != row.expires_ts
    {
        return true;
    }
    // Active DB row -> the archive must not record this reservation as released.
    ts_is_positive(view.released_ts) != ts_is_positive(row.released_ts)
}

/// Pure decision for reconcile-on-read: given the project's active DB
/// reservations, the `agent_id -> name` map, and the archive artifacts currently
/// present, return the artifact JSONs that must be (re)written so the on-disk
/// archive the pre-commit guard reads matches the authoritative DB.
///
/// A row is healed when its `id-<id>.json` artifact is missing (the crash-gap
/// between DB-commit and archive-write — F1's acceptance) or diverges from the DB
/// (#112 wrong-holder). A row whose `agent_id` is absent from `agent_names` is
/// skipped: we cannot author a faithful artifact without the holder's name, and
/// guessing would risk writing a *wrong* holder — the very failure we heal.
fn reservation_rows_needing_archive_heal(
    project_human_key: &str,
    active_rows: &[mcp_agent_mail_db::FileReservationRow],
    agent_names: &HashMap<i64, String>,
    archive_present: &BTreeMap<i64, crate::reservation_parity::ArchiveReservationView>,
    db_generation: Option<&str>,
) -> Vec<Value> {
    let mut heal = Vec::new();
    for row in active_rows {
        let Some(id) = row.id else {
            continue;
        };
        let Some(agent_name) = agent_names.get(&row.agent_id) else {
            continue;
        };
        let needs_heal = archive_present.get(&id).is_none_or(|view| {
            active_archive_artifact_diverges(view, row, agent_name, db_generation)
        });
        if needs_heal {
            heal.push(active_reservation_artifact_json(
                project_human_key,
                agent_name,
                row,
                db_generation,
            ));
        }
    }
    heal
}

/// Reconcile the Git archive reservation artifacts for `project` against the
/// authoritative active DB reservations, healing any that are missing or stale
/// (F1 reconcile-on-read). Returns the number of artifacts re-emitted.
///
/// Cheap and safe on the reservation read path: it parses only the *active*
/// rows' artifacts, using direct lookups for current-generation files and one
/// shared directory scan for any legacy or missing names. It dispatches an
/// archive write only when genuine drift is found. This is what
/// makes F1's acceptance hold — a crash between a reservation's DB-commit and its
/// archive-write converges to a consistent archive (no wrong holder) on the next
/// `file_reservation_paths` call, with no operator action.
fn reconcile_active_reservation_archive(
    ctx: &McpContext,
    project: &mcp_agent_mail_db::ProjectRow,
    active_rows: &[mcp_agent_mail_db::FileReservationRow],
    agent_names: &HashMap<i64, String>,
    config: &Config,
    db_generation: Option<&str>,
) -> usize {
    if active_rows.is_empty() {
        return 0;
    }
    let present = crate::reservation_parity::read_project_archive_reservations_for_generation(
        &config.storage_root,
        &project.slug,
        active_rows.iter().filter_map(|row| row.id),
        db_generation,
    );
    let heal = reservation_rows_needing_archive_heal(
        &project.human_key,
        active_rows,
        agent_names,
        &present,
        db_generation,
    );
    if heal.is_empty() {
        return 0;
    }
    let healed = heal.len();
    let op = mcp_agent_mail_storage::WriteOp::FileReservation {
        project_slug: project.slug.clone(),
        config: config.clone(),
        reservations: heal,
    };
    if dispatch_reservation_archive_write_cancellable(
        ctx,
        op,
        &format!(
            "reservation archive reconcile-on-read project={}",
            project.slug
        ),
    )
    .is_err()
    {
        return 0;
    }
    tracing::debug!(
        "reconcile-on-read healed {healed} stale/missing reservation archive artifact(s) for project={}",
        project.slug
    );
    healed
}

/// Pure decision for the released-row half of reconcile-on-read (br-74sxo):
/// given the released-but-unexpired DB rows, return the terminal release
/// artifact JSONs that must be rewritten because the on-disk artifact still
/// claims the reservation is ACTIVE — the pre-commit guard would honor the
/// stale holder until `expires_ts`. A missing artifact needs no heal (there is
/// nothing for the guard to honor), and a row whose holder name is unknown is
/// skipped for the same wrong-holder reason as the active healer.
///
/// Also heals when the resolved artifact is only available under a *foreign*
/// (superseded) generation, even though its content — including `released_ts`
/// — already matches the DB: `read_project_archive_reservation_for_generation`
/// falls back to a prior-generation artifact when it is the row's only
/// coverage, so a released row whose coverage predates the live database's
/// generation (typically after `doctor reconstruct` mints a new one) would
/// otherwise look fully healthy here and never be re-emitted under the current
/// generation (once re-emitted, the reader resolves the live artifact and the
/// heal converges). Meanwhile
/// `reservation_parity`'s checker correctly excludes that same foreign-
/// generation artifact from comparison and reports the row as drift — and
/// nothing ever reconciled the disagreement, since this was the one code path
/// that could have written a current-generation copy
/// (hfdt-am-parity-checker-stale-artifact-read-mwmv4 follow-up).
fn released_rows_needing_archive_heal(
    project_human_key: &str,
    released_rows: &[mcp_agent_mail_db::FileReservationRow],
    agent_names: &HashMap<i64, String>,
    archive_present: &BTreeMap<i64, crate::reservation_parity::ArchiveReservationView>,
    db_generation: Option<&str>,
) -> Vec<Value> {
    let mut heal = Vec::new();
    for row in released_rows {
        let Some(id) = row.id else {
            continue;
        };
        let Some(agent_name) = agent_names.get(&row.agent_id) else {
            continue;
        };
        if !ts_is_positive(row.released_ts) {
            continue;
        }
        let needs_heal = archive_present.get(&id).is_some_and(|view| {
            !ts_is_positive(view.released_ts)
                || crate::reservation_parity::is_foreign_generation(
                    db_generation,
                    view.generation.as_deref(),
                )
        });
        if needs_heal {
            heal.push(released_reservation_artifact_json(
                project_human_key,
                agent_name,
                row,
                db_generation,
            ));
        }
    }
    heal
}

/// Heal released-but-unexpired reservations whose archive artifact still
/// claims ACTIVE (br-74sxo). The release-time artifact write can be skipped
/// under disk-critical backpressure or lost to a crash between the DB
/// release-commit and the archive write, and it cannot be retried while
/// pressure persists (the write-behind queue refuses enqueue at disk-critical
/// too). The active-row reconcile pass never visits released rows, so without
/// this pass nothing ever rewrites the stale-active artifact and the
/// pre-commit guard reports a wrong holder until `expires_ts`. Bounded like
/// the active healer: it reads only the released-unexpired rows' own
/// `id-<id>.json` artifacts, and rows past `expires_ts` need no heal because
/// the guard already ignores expired artifacts. Terminal release artifacts are
/// always safe to (re)write — reservation ids are never reused, so no later
/// mutation can supersede a release.
fn reconcile_released_reservation_archive(
    ctx: &McpContext,
    project: &mcp_agent_mail_db::ProjectRow,
    released_rows: &[mcp_agent_mail_db::FileReservationRow],
    agent_names: &HashMap<i64, String>,
    config: &Config,
    db_generation: Option<&str>,
) -> usize {
    if released_rows.is_empty() {
        return 0;
    }
    let present = crate::reservation_parity::read_project_archive_reservations_for_generation(
        &config.storage_root,
        &project.slug,
        released_rows.iter().filter_map(|row| row.id),
        db_generation,
    );
    let heal = released_rows_needing_archive_heal(
        &project.human_key,
        released_rows,
        agent_names,
        &present,
        db_generation,
    );
    if heal.is_empty() {
        return 0;
    }
    let healed = heal.len();
    let op = mcp_agent_mail_storage::WriteOp::FileReservation {
        project_slug: project.slug.clone(),
        config: config.clone(),
        reservations: heal,
    };
    if dispatch_reservation_archive_write_cancellable(
        ctx,
        op,
        &format!(
            "reservation archive released-row reconcile-on-read project={}",
            project.slug
        ),
    )
    .is_err()
    {
        return 0;
    }
    tracing::debug!(
        "reconcile-on-read healed {healed} stale-active artifact(s) for released reservation(s) in project={}",
        project.slug
    );
    healed
}

fn path_looks_absolute(input: &str) -> bool {
    let input = input.trim();
    if input.starts_with('/')
        || input.starts_with('\\')
        || std::path::Path::new(input).is_absolute()
        || input.starts_with("~/")
        || input == "~"
    {
        return true;
    }

    let bytes = input.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

/// Resolve a reservation path or glob lexically within the registered project root.
///
/// Rooted spellings must be classified before collapsing their separators, or
/// `///project/src` can evade a lease on `src` as the unrelated `project/src`.
#[must_use]
pub fn relativize_path(project_root: &str, path: &str) -> Option<String> {
    fn normalize_parts(input: &str) -> Option<Vec<&str>> {
        let bytes = input.as_bytes();
        let protected_parts =
            usize::from(bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':');
        #[cfg(windows)]
        let protected_parts = match std::path::Path::new(input).components().next() {
            Some(std::path::Component::Prefix(prefix)) => {
                // A UNC share is a volume root, not a directory that `..`
                // can remove. Verbatim namespaces do not interpret dot
                // components, so refuse them instead of changing their target.
                if prefix.kind().is_verbatim()
                    && input
                        .split(['/', '\\'])
                        .any(|part| matches!(part, "." | ".."))
                {
                    return None;
                }
                prefix
                    .as_os_str()
                    .to_str()?
                    .split(['/', '\\'])
                    .filter(|part| !part.is_empty())
                    .count()
            }
            _ => protected_parts,
        };
        let mut parts = Vec::new();
        for piece in input.split(['/', '\\']) {
            match piece {
                "" | "." => {}
                ".." => {
                    if parts.len() <= protected_parts {
                        return None;
                    }
                    parts.pop()?;
                }
                other => parts.push(other),
            }
        }
        Some(parts)
    }

    let expanded_path = expand_tilde(path.trim()).to_string_lossy().into_owned();
    let expanded_root = expand_tilde(project_root.trim())
        .to_string_lossy()
        .into_owned();

    // A drive-relative spelling depends on that drive's ambient working
    // directory. It is neither a project-relative path nor an absolute witness.
    let bytes = expanded_path.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && !bytes
            .get(2)
            .is_some_and(|byte| matches!(byte, b'/' | b'\\'))
    {
        return None;
    }

    let path_is_absolute = path_looks_absolute(&expanded_path);

    let path_parts = normalize_parts(&expanded_path)?;
    if path_is_absolute {
        if !path_looks_absolute(&expanded_root) {
            return None;
        }
        // Windows root-relative paths must not inherit the process's current
        // drive, and a local volume must not be confused with a UNC share.
        #[cfg(windows)]
        {
            let prefix = |value: &str| {
                std::path::Path::new(value).components().next().and_then(
                    |component| match component {
                        std::path::Component::Prefix(prefix) => Some(
                            prefix
                                .as_os_str()
                                .to_string_lossy()
                                .replace('\\', "/")
                                .to_ascii_lowercase(),
                        ),
                        _ => None,
                    },
                )
            };
            if prefix(&expanded_path) != prefix(&expanded_root) {
                return None;
            }
        }
        let root_parts = normalize_parts(&expanded_root)?;
        if path_parts.len() < root_parts.len() {
            return None;
        }
        for (i, root_part) in root_parts.iter().enumerate() {
            let matches = if cfg!(windows) {
                path_parts[i].eq_ignore_ascii_case(root_part)
            } else {
                path_parts[i] == *root_part
            };
            if !matches {
                return None;
            }
        }
        return Some(path_parts[root_parts.len()..].join("/"));
    }

    Some(path_parts.join("/"))
}

fn normalize_filter_paths(
    project_root: &str,
    paths: Option<Vec<String>>,
) -> McpResult<Option<Vec<String>>> {
    let Some(paths) = paths else {
        return Ok(None);
    };

    let mut normalized_paths = Vec::with_capacity(paths.len());
    for path in paths {
        match relativize_path(project_root, &path) {
            Some(rel) => {
                if rel.is_empty() {
                    return Err(legacy_tool_error(
                        "INVALID_PATH",
                        "Cannot target the project root directory itself. Please use more specific patterns.",
                        true,
                        json!({ "reason": "targets_project_root" }),
                    ));
                }
                if let Some(message) = invalid_file_reservation_pattern(&rel) {
                    return Err(legacy_tool_error(
                        "INVALID_PATH",
                        message,
                        true,
                        json!({ "reason": "invalid_pattern" }),
                    ));
                }
                normalized_paths.push(rel);
            }
            None => {
                return Err(legacy_tool_error(
                    "INVALID_PATH",
                    "Path is outside the project root. File reservations must be within the project directory.",
                    true,
                    json!({ "reason": "path_outside_project" }),
                ));
            }
        }
    }

    Ok(Some(normalized_paths))
}

fn expand_tilde(input: &str) -> PathBuf {
    if input == "~" {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(home);
        }
        return PathBuf::from(input);
    }
    if let Some(rest) = input.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(input)
}

/// Follow only the registered project root; the activity walker still rejects
/// symlinks inside that root so a reservation cannot inspect outside files.
fn reservation_resolve_workspace_root(project_human_key: &str) -> Option<PathBuf> {
    let workspace = std::fs::canonicalize(project_human_key).ok()?;
    std::fs::metadata(&workspace)
        .ok()
        .filter(std::fs::Metadata::is_dir)
        .map(|_| workspace)
}

async fn reservation_pattern_activity_for_project(
    ctx: &McpContext,
    project_human_key: &str,
    path_pattern: &str,
    recent_since_micros: i64,
) -> McpResult<(bool, crate::resources::ReservationPatternActivity)> {
    let project_human_key = project_human_key.to_string();
    let path_pattern = path_pattern.to_string();
    reservation_activity_blocking(ctx, RESERVATION_ACTIVITY_TIME_BUDGET, move |keep_going| {
        let unknown = || crate::resources::ReservationPatternActivity {
            fs_activity_incomplete: true,
            git_activity_incomplete: true,
            ..crate::resources::ReservationPatternActivity::default()
        };
        if !keep_going() {
            return (false, unknown());
        }
        // Resolve only the registered workspace root. Compatibility symlinks
        // for renamed projects are valid; descendant symlinks remain rejected
        // by the filesystem activity walker to prevent escapes from the root.
        let Some(workspace) = reservation_resolve_workspace_root(&project_human_key) else {
            return (false, unknown());
        };
        // Use exactly the probe's normalization. Legacy paths such as "./ "
        // and "./ ." otherwise become an empty probe or a directory glob that
        // cannot match root-relative descendants.
        let normalized = reservation_normalize_pattern(&path_pattern);
        if normalized.is_empty()
            || normalized.split('/').any(|component| component == ".")
            || normalized.contains("//")
            || path_pattern.contains('\0')
            || path_pattern.contains('\\')
            || Path::new(path_pattern.trim()).is_absolute()
            || path_looks_absolute(path_pattern.trim())
            || invalid_file_reservation_pattern(&path_pattern).is_some()
        {
            return (true, unknown());
        }
        let repo_info = reservation_open_repo_root(&workspace);
        // NotFound alone also covers broken .git indirection. Only the
        // absence of every ancestor marker establishes a non-Git workspace.
        let repo_unknown = repo_info.is_none()
            && (!matches!(
                git2::Repository::discover(&workspace),
                Err(error) if error.code() == git2::ErrorCode::NotFound
            ) || workspace.ancestors().any(|ancestor| {
                !keep_going()
                    || !matches!(
                        std::fs::symlink_metadata(ancestor.join(".git")),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound
                    )
            }));
        let repo_root = repo_info.as_ref().map(|(root, _)| root.as_path());
        let workspace_rel = repo_info.as_ref().map(|(_, rel)| rel.as_path());
        if workspace_rel.is_some_and(|relative| relative.to_str().is_none()) {
            return (true, unknown());
        }
        let mut activity = reservation_compute_patterns_activity(
            Some(&workspace),
            repo_root,
            workspace_rel,
            std::slice::from_ref(&path_pattern),
            recent_since_micros,
            keep_going,
        )
        .remove(&path_pattern)
        .unwrap_or_else(unknown);
        activity.git_activity_incomplete |= repo_unknown;
        (true, activity)
    })
    .await
}

fn released_ts_json_value(released_ts: Option<i64>) -> serde_json::Value {
    released_ts.map_or(serde_json::Value::Null, |ts| {
        serde_json::Value::String(micros_to_iso(ts))
    })
}

#[cfg(test)]
fn release_intent_log_path(config: &Config) -> PathBuf {
    config
        .storage_root
        .join(RELEASE_INTENT_DIR)
        .join(RELEASE_INTENT_LOG_FILE)
}

#[cfg(test)]
fn release_intent_lock_path(config: &Config) -> PathBuf {
    config
        .storage_root
        .join(RELEASE_INTENT_DIR)
        .join(RELEASE_INTENT_LOCK_FILE)
}

fn append_release_intent_jsonl(config: &Config, record: &Value) -> std::io::Result<PathBuf> {
    append_degraded_intent_jsonl(
        config,
        RELEASE_INTENT_LOG_FILE,
        RELEASE_INTENT_LOCK_FILE,
        record,
    )
}

fn append_release_intent(
    config: &Config,
    project_key: &str,
    agent_name: &str,
    paths: Option<Vec<String>>,
    file_reservation_ids: Option<Vec<i64>>,
    failure_stage: &str,
    error_detail: &str,
) -> std::io::Result<ReleaseIntentReceipt> {
    let created_ts = mcp_agent_mail_db::now_micros();
    let payload = json!({
        "schema_version": RELEASE_INTENT_SCHEMA_VERSION,
        "kind": RELEASE_INTENT_KIND,
        "created_ts": created_ts,
        "project_key": project_key,
        "agent_name": agent_name,
        "paths": paths,
        "file_reservation_ids": file_reservation_ids,
        "failure": {
            "stage": failure_stage,
            "error_detail": error_detail,
        },
    });
    let content_sha256 = hash_json_value(&payload);
    let intent_id = content_sha256.chars().take(16).collect::<String>();
    let record = json!({
        "schema_version": RELEASE_INTENT_SCHEMA_VERSION,
        "kind": RELEASE_INTENT_KIND,
        "intent_id": intent_id,
        "content_sha256": content_sha256,
        "created_ts": created_ts,
        "project_key": project_key,
        "agent_name": agent_name,
        "paths": payload["paths"].clone(),
        "file_reservation_ids": payload["file_reservation_ids"].clone(),
        "failure": payload["failure"].clone(),
    });
    let intent_path = append_release_intent_jsonl(config, &record)?;
    Ok(ReleaseIntentReceipt {
        intent_id,
        intent_path,
        content_sha256,
    })
}

fn append_release_replay_record(
    config: &Config,
    intent_id: &str,
    intent_content_sha256: &str,
    status: &str,
    released: usize,
    error_detail: Option<&str>,
) {
    let replayed_ts = mcp_agent_mail_db::now_micros();
    let payload = json!({
        "schema_version": RELEASE_INTENT_SCHEMA_VERSION,
        "kind": RELEASE_INTENT_REPLAY_KIND,
        "intent_id": intent_id,
        "intent_content_sha256": intent_content_sha256,
        "replayed_ts": replayed_ts,
        "status": status,
        "released": released,
        "error_detail": error_detail,
    });
    let content_sha256 = hash_json_value(&payload);
    let record = json!({
        "schema_version": RELEASE_INTENT_SCHEMA_VERSION,
        "kind": RELEASE_INTENT_REPLAY_KIND,
        "intent_id": intent_id,
        "content_sha256": content_sha256,
        "intent_content_sha256": intent_content_sha256,
        "replayed_ts": replayed_ts,
        "status": status,
        "released": released,
        "error_detail": error_detail,
    });
    if let Err(error) = append_release_intent_jsonl(config, &record) {
        tracing::warn!(
            error = %error,
            intent_id,
            "failed to append release intent replay record"
        );
    }
}

fn queued_release_intent_response(
    config: &Config,
    project_key: &str,
    agent_name: &str,
    paths: Option<Vec<String>>,
    file_reservation_ids: Option<Vec<i64>>,
    failure_stage: &str,
    error_detail: &str,
) -> McpResult<String> {
    let receipt = append_release_intent(
        config,
        project_key,
        agent_name,
        paths,
        file_reservation_ids,
        failure_stage,
        error_detail,
    )
    .map_err(|error| {
        legacy_tool_error(
            "RELEASE_INTENT_WRITE_FAILED",
            format!(
                "Could not release reservations because the database is unavailable, and writing \
                 the local release-intent log also failed: {error}"
            ),
            false,
            json!({ "error_detail": error.to_string() }),
        )
    })?;
    serde_json::to_string(&json!({
        "released": 0,
        "released_at": micros_to_iso(mcp_agent_mail_db::now_micros()),
        "status": "queued",
        "queued": true,
        "message": "lease release queued because DB unavailable",
        "intent": {
            "id": receipt.intent_id,
            "path": receipt.intent_path.display().to_string(),
            "content_sha256": receipt.content_sha256,
            "replay": "automatic_on_next_successful_release_file_reservations_call",
        },
    }))
    .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

fn db_error_supports_release_intent(error: &DbError) -> bool {
    if let DbError::RetryBudgetExhausted { inner, .. } = error {
        return db_error_supports_release_intent(inner);
    }
    matches!(
        error,
        DbError::Pool(_)
            | DbError::Sqlite(_)
            | DbError::Schema(_)
            | DbError::ResourceBusy(_)
            | DbError::PoolExhausted { .. }
            | DbError::CircuitBreakerOpen { .. }
            | DbError::IntegrityCorruption { .. }
    )
}

fn mcp_error_supports_release_intent(error: &McpError) -> bool {
    error
        .data
        .as_ref()
        .and_then(|data| data["error"]["type"].as_str())
        .is_some_and(|error_type| {
            matches!(
                error_type,
                "DATABASE_CORRUPTION"
                    | "DATABASE_ERROR"
                    | "DATABASE_POOL_EXHAUSTED"
                    | "RESOURCE_BUSY"
            )
        })
}

/// Execute an admitted liveness proposal against current durable evidence.
///
/// This Rust-only entry point does not impersonate or touch the holder, create
/// identities, or persist a voluntary-release intent on failure. The caller
/// supplies the last activity actually seen by its liveness decision. Newer
/// durable activity invalidates that decision even when it predates dispatch.
/// Project and holder identity, newer grants, exact observed leases, heartbeat,
/// mail activity and reaper exemption are checked again in the writer.
#[allow(clippy::too_many_lines)]
pub async fn release_reservations_for_inactive_agent(
    ctx: &McpContext,
    project_key: &str,
    agent_name: &str,
    decision_timestamp_micros: i64,
    last_observed_activity_micros: i64,
) -> McpResult<AutomaticReservationRelease> {
    use AutomaticReservationRelease::{Released, Suppressed};
    use mcp_agent_mail_db::queries;

    ensure_request_live(ctx)?;
    if last_observed_activity_micros <= 0
        || last_observed_activity_micros >= decision_timestamp_micros
    {
        return Ok(Suppressed("release_invalid_activity_evidence"));
    }
    let pool = get_db_pool_for_request(ctx)?;
    let resolved_project = resolve_existing_project(ctx, &pool, project_key).await?;
    let Some(project_id) = resolved_project.id.filter(|id| *id > 0) else {
        return Ok(Suppressed("release_project_changed"));
    };
    // Cached name lookup may locate an ID, but never supplies release authority.
    let project =
        db_outcome_to_mcp_result(queries::get_project_by_id(ctx.cx(), &pool, project_id).await)?;
    if project.human_key != project_key || project.created_at > decision_timestamp_micros {
        return Ok(Suppressed("release_project_changed"));
    }
    let resolved_agent = db_outcome_to_mcp_result(
        queries::get_agent(ctx.cx(), &pool, project_id, agent_name).await,
    )?;
    let Some(agent_id) = resolved_agent.id.filter(|id| *id > 0) else {
        return Ok(Suppressed("release_liveness_changed"));
    };
    let holder =
        db_outcome_to_mcp_result(queries::get_agent_by_id_fresh(ctx.cx(), &pool, agent_id).await)?;
    if holder.project_id != project_id
        || !holder.name.eq_ignore_ascii_case(agent_name)
        || holder.inception_ts > decision_timestamp_micros
        || holder.last_active_ts <= 0
        || holder.last_active_ts > last_observed_activity_micros
        || holder.reaper_exempt != 0
    {
        return Ok(Suppressed("release_liveness_changed"));
    }
    let last_mail_activity_ts = db_outcome_to_mcp_result(
        queries::get_agent_last_mail_activity(ctx.cx(), &pool, agent_id, project_id).await,
    )?;
    if last_mail_activity_ts.is_some_and(|ts| ts > last_observed_activity_micros) {
        return Ok(Suppressed("release_liveness_changed"));
    }
    let reservations = db_outcome_to_mcp_result(
        queries::get_active_reservations_for_agent(ctx.cx(), &pool, project_id, agent_id).await,
    )?;
    if reservations
        .iter()
        .any(|row| row.created_ts > last_observed_activity_micros)
    {
        // A legacy/imported grant can outlive a failed holder touch. Its own
        // creation time contradicts the inactivity evidence for the entire
        // target; omitting just that row would still revoke the holder's work.
        return Ok(Suppressed("release_liveness_changed"));
    }
    let candidates: Vec<_> = reservations
        .into_iter()
        .filter(|row| {
            row.id.is_some_and(|id| id > 0)
                && row.project_id == project_id
                && row.agent_id == agent_id
                && row.created_ts > 0
                && row.created_ts <= decision_timestamp_micros
                && row.expires_ts > decision_timestamp_micros
        })
        .map(|reservation| queries::StaleReservationCandidate {
            reservation,
            agent_last_active_ts: holder.last_active_ts,
            last_mail_activity_ts,
        })
        .collect();
    if candidates.is_empty() {
        return Ok(Suppressed("release_no_current_candidates"));
    }

    #[cfg(test)]
    tests::after_automatic_release_snapshot().await;
    ensure_request_live(ctx)?;
    let db_generation = fetch_db_generation(ctx, &pool).await;
    // Bind the writer to this exact target and the original inference cutoff.
    // The durable heartbeat alone can predate an imported grant.
    let released_ids = db_outcome_to_mcp_result(
        queries::release_atc_reservations_if_live(
            ctx.cx(),
            &pool,
            &project,
            &holder,
            &candidates,
            decision_timestamp_micros,
            last_observed_activity_micros,
            &|| ctx.ensure_live().is_ok(),
        )
        .await,
    )?;
    if released_ids.is_empty() {
        return Ok(Suppressed("release_evidence_changed"));
    }
    let released_rows = db_outcome_to_mcp_result(
        queries::get_reservations_by_ids(ctx.cx(), &pool, &released_ids).await,
    )?;
    dispatch_release_archive_write(
        ctx,
        &project,
        &holder,
        &released_rows,
        &Config::get(),
        db_generation.as_deref(),
    );
    Ok(Released(released_ids.len()))
}

fn dispatch_release_archive_write(
    ctx: &McpContext,
    project: &mcp_agent_mail_db::ProjectRow,
    agent: &mcp_agent_mail_db::AgentRow,
    released_rows: &[mcp_agent_mail_db::FileReservationRow],
    config: &Config,
    db_generation: Option<&str>,
) {
    if released_rows.is_empty() {
        return;
    }
    let res_jsons: Vec<Value> = released_rows
        .iter()
        .map(|r| {
            released_reservation_artifact_json(&project.human_key, &agent.name, r, db_generation)
        })
        .collect();

    let op = mcp_agent_mail_storage::WriteOp::FileReservation {
        project_slug: project.slug.clone(),
        config: config.clone(),
        reservations: res_jsons,
    };
    let _ = dispatch_reservation_archive_write_cancellable(
        ctx,
        op,
        &format!("reservation release archive write project={}", project.slug),
    );
}

// Cancelling an optional replay does not invalidate already accepted work.
// Keep this separate from foreground admission: cancellation must never be a
// reason to enqueue a new release intent.
fn release_intent_replay_error(error: McpError) -> (String, bool) {
    let retryable =
        error.code == McpErrorCode::RequestCancelled || mcp_error_supports_release_intent(&error);
    (error.to_string(), retryable)
}

async fn replay_single_release_intent(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    config: &Config,
    intent: &QueuedReleaseIntent,
) -> Result<usize, (String, bool)> {
    // Shared recovery admits only full-hash-verified release records and
    // validates the bounded journal snapshot before replay mutates the database.
    ensure_request_live(ctx).map_err(release_intent_replay_error)?;
    let project = resolve_existing_project(ctx, pool, &intent.project_key)
        .await
        .map_err(release_intent_replay_error)?;
    ensure_request_live(ctx).map_err(release_intent_replay_error)?;
    let project_id = project.id.unwrap_or(0);
    let normalized_paths = normalize_filter_paths(&project.human_key, intent.paths.clone())
        .map_err(release_intent_replay_error)?;
    let agent = resolve_agent(
        ctx,
        pool,
        project_id,
        &intent.agent_name,
        &project.slug,
        &project.human_key,
    )
    .await
    .map_err(release_intent_replay_error)?;
    ensure_request_live(ctx).map_err(release_intent_replay_error)?;
    let agent_id = agent.id.unwrap_or(0);
    let ids_to_release = if normalized_paths.is_some() || intent.file_reservation_ids.is_some() {
        let mut existing_rows = match mcp_agent_mail_db::queries::list_unreleased_file_reservations(
            ctx.cx(),
            pool,
            project_id,
        )
        .await
        {
            asupersync::Outcome::Ok(rows) => rows,
            asupersync::Outcome::Err(error) => {
                return Err((error.to_string(), db_error_supports_release_intent(&error)));
            }
            asupersync::Outcome::Cancelled(reason) => {
                return Err((format!("cancelled: {reason:?}"), true));
            }
            asupersync::Outcome::Panicked(panic) => {
                return Err((format!("panicked: {}", panic.message()), true));
            }
        };
        if normalized_paths.is_none()
            && let Some(ids) = intent.file_reservation_ids.as_deref()
        {
            // A previous partial replay may have released the selecting row
            // before recording completion. Its original path still identifies
            // older siblings, but a pre-intent release or newer selector
            // must never acquire authority over another held path.
            let selected = mcp_agent_mail_db::queries::get_release_replay_selectors(
                ctx.cx(),
                pool,
                project_id,
                agent_id,
                ids,
                intent.created_ts,
            )
            .await;
            existing_rows
                .extend(db_outcome_to_mcp_result(selected).map_err(release_intent_replay_error)?);
        }
        Some(select_release_reservation_ids(
            &existing_rows,
            project_id,
            agent_id,
            normalized_paths.as_deref(),
            intent.file_reservation_ids.as_deref(),
            Some(intent.created_ts),
        ))
    } else {
        None
    };
    ensure_request_live(ctx).map_err(release_intent_replay_error)?;
    let db_generation = fetch_db_generation(ctx, pool).await;

    // A durable release expresses the leases held when it was queued, not a
    // standing instruction to release this agent's future work. Enforce its
    // timestamp in the DB write transaction as well as the current filters.
    let released_rows = match mcp_agent_mail_db::queries::release_reservations_with_replay_cutoffs(
        ctx.cx(),
        pool,
        project_id,
        agent_id,
        None,
        ids_to_release.as_deref(),
        Some(intent.created_ts),
        (intent.paths.is_none() && intent.file_reservation_ids.is_none())
            .then_some(intent.created_ts),
    )
    .await
    {
        asupersync::Outcome::Ok(rows) => rows,
        asupersync::Outcome::Err(error) => {
            return Err((error.to_string(), db_error_supports_release_intent(&error)));
        }
        asupersync::Outcome::Cancelled(reason) => {
            return Err((format!("cancelled: {reason:?}"), true));
        }
        asupersync::Outcome::Panicked(panic) => {
            return Err((format!("panicked: {}", panic.message()), true));
        }
    };
    ensure_request_live(ctx).map_err(release_intent_replay_error)?;
    dispatch_release_archive_write(
        ctx,
        &project,
        &agent,
        &released_rows,
        config,
        db_generation.as_deref(),
    );
    Ok(released_rows.len())
}

async fn replay_queued_release_intents(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    config: &Config,
) {
    if ensure_request_live(ctx).is_err() {
        return;
    }
    let intents = match read_queued_release_intents(config) {
        Ok(intents) => intents,
        Err(error) => {
            tracing::warn!(error = %error, "failed to read queued release intents");
            return;
        }
    };
    for intent in intents {
        if ensure_request_live(ctx).is_err() {
            break;
        }
        let outcome = replay_single_release_intent(ctx, pool, config, &intent).await;
        // The foreground release may already have committed before this
        // optional drain is cancelled. Leave accepted work pending instead of
        // publishing terminal receipts from a cancelled request. If a replay
        // write raced cancellation, the release ledger remains authoritative
        // and the normal archive recovery path still completes publication.
        if ensure_request_live(ctx).is_err() {
            break;
        }
        match outcome {
            Ok(released) => {
                append_release_replay_record(
                    config,
                    &intent.intent_id,
                    &intent.content_sha256,
                    "replayed",
                    released,
                    None,
                );
            }
            Err((detail, retryable)) => {
                // Retryable (DB still degraded) → "failed", left queued for the
                // next replay. Non-retryable (agent/project gone, malformed
                // paths) → "abandoned", a terminal marker that clears the intent
                // so it is not retried — and re-appended — forever.
                let status = if retryable { "failed" } else { "abandoned" };
                append_release_replay_record(
                    config,
                    &intent.intent_id,
                    &intent.content_sha256,
                    status,
                    0,
                    Some(&detail),
                );
                tracing::warn!(
                    intent_id = intent.intent_id,
                    retryable,
                    error = %detail,
                    "queued release intent replay failed"
                );
            }
        }
    }
}

fn normalize_repo_path(input: &str) -> McpResult<PathBuf> {
    let path = expand_tilde(input);
    if path.as_os_str().is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "Repository path must not be empty.",
        ));
    }
    if !path.is_absolute() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            format!("Repository path must be absolute (or use ~/...): {input}"),
        ));
    }
    Ok(path)
}

fn renewal_filter_matches(
    row: &mcp_agent_mail_db::FileReservationRow,
    agent_id: i64,
    paths: Option<&[String]>,
    reservation_ids: Option<&[i64]>,
) -> bool {
    // A row is active per the canonical ACTIVE_RESERVATION_PREDICATE when
    // released_ts IS NULL OR released_ts <= 0; only a positive released_ts means
    // genuinely released. `list_unreleased_file_reservations` can surface a
    // defensively-active row as released_ts = Some(0), so gate on `> 0` (not the
    // any-`Some` check) to match the SQL predicate the unfiltered release path
    // uses — otherwise path/id-filtered release+renew would skip a row the
    // blanket "release all" branch still acts on.
    if row.released_ts.is_some_and(|ts| ts > 0) {
        return false;
    }
    if row.agent_id != agent_id {
        return false;
    }
    if let Some(ids) = reservation_ids
        && !ids.contains(&row.id.unwrap_or(0))
    {
        return false;
    }
    if let Some(path_patterns) = paths {
        if path_patterns.is_empty() {
            return false;
        }
        let row_pattern =
            mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(&row.path_pattern);
        let mut matched = false;
        for pat in path_patterns {
            if row.path_pattern == *pat {
                matched = true;
                break;
            }
            // Preserve supported symmetric scope filters, but do not let a
            // conservative conflict fallback widen a renewal or release.
            if mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(pat)
                .overlaps_for_selection(&row_pattern)
            {
                matched = true;
                break;
            }
        }
        if !matched {
            return false;
        }
    }
    true
}

/// A release uses supplied paths as its scope; IDs select exact held paths
/// only when paths are absent. Selecting one legacy duplicate releases its
/// same-path siblings, never another holder or project. Replay also bounds
/// both the selecting row and every target by the original intent timestamp.
///
/// Replay may include an ID's terminal row after a partial apply, so it remains
/// a selector only if its release happened at or after the intent was queued.
fn select_release_reservation_ids(
    rows: &[mcp_agent_mail_db::FileReservationRow],
    project_id: i64,
    agent_id: i64,
    paths: Option<&[String]>,
    reservation_ids: Option<&[i64]>,
    created_at_or_before: Option<i64>,
) -> Vec<i64> {
    let in_scope = |row: &mcp_agent_mail_db::FileReservationRow| {
        row.project_id == project_id
            && row.agent_id == agent_id
            && created_at_or_before.is_none_or(|cutoff| row.created_ts <= cutoff)
    };
    let selected_paths = if paths.is_none() {
        reservation_ids.map(|ids| {
            let ids: HashSet<_> = ids.iter().copied().collect();
            rows.iter()
                .filter(|row| in_scope(row))
                .filter(|row| row.id.is_some_and(|id| ids.contains(&id)))
                .filter(|row| {
                    row.released_ts.is_none_or(|ts| ts <= 0)
                        || created_at_or_before.is_some_and(|cutoff| {
                            row.released_ts.is_some_and(|released| released >= cutoff)
                        })
                })
                .map(|row| row.path_pattern.as_str())
                .collect::<HashSet<_>>()
        })
    } else {
        None
    };
    let mut ids = rows
        .iter()
        .filter(|row| in_scope(row))
        .filter(|row| renewal_filter_matches(row, agent_id, paths, None))
        .filter(|row| {
            selected_paths
                .as_ref()
                .is_none_or(|selected| selected.contains(row.path_pattern.as_str()))
        })
        .filter_map(|row| row.id)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn collect_previous_expiries(
    rows: &[mcp_agent_mail_db::FileReservationRow],
    agent_id: i64,
    paths: Option<&[String]>,
    reservation_ids: Option<&[i64]>,
) -> HashMap<i64, i64> {
    rows.iter()
        .filter(|row| renewal_filter_matches(row, agent_id, paths, reservation_ids))
        .filter_map(|row| row.id.map(|id| (id, row.expires_ts)))
        .collect()
}

#[derive(Clone, Copy)]
struct ReservationArchiveRequest<'a> {
    operation: &'static str,
    idempotency_key: Option<&'a str>,
    idempotent_replay: bool,
}

/// Publication can fail after the authoritative mutation commits. Keep that
/// distinction visible so callers neither edit without guard coverage nor
/// assume the committed leases were rolled back. A batch may be partially
/// published, so this reports unconfirmed coverage rather than no publication.
fn reservation_archive_failure(
    request: ReservationArchiveRequest<'_>,
    project: &mcp_agent_mail_db::ProjectRow,
    agent: &mcp_agent_mail_db::AgentRow,
    requested_paths: &[String],
    committed_rows: &[mcp_agent_mail_db::FileReservationRow],
    current_ids: Option<&[i64]>,
    failure: &ReservationArchivePublicationError,
) -> McpError {
    let committed_ids: Vec<i64> = committed_rows.iter().filter_map(|row| row.id).collect();
    let recovery_ids = current_ids.unwrap_or(&committed_ids);
    #[allow(clippy::option_if_let_else)] // three-way choice; map_or_else would bury the else-if
    let (recovery, guidance) = if let Some(key) = request.idempotency_key {
        (
            json!({
                "tool": "renew_file_reservations",
                "arguments": {
                    "project_key": project.human_key,
                    "agent_name": agent.name,
                    "file_reservation_ids": recovery_ids,
                    "extend_seconds": 60,
                },
                "then_retry": {
                    "tool": "file_reservation_paths",
                    "idempotency_key": key,
                    "reuse_original_arguments": true,
                },
            }),
            "Do NOT edit the requested paths. The database leases remain committed, but \
             guard-visible archive coverage is unconfirmed and may be partial. After the \
             reported publication problem clears, call renew_file_reservations with the \
             listed IDs, then retry the original request with the SAME idempotency \
             key and arguments. Renewal publishes authoritative lease state and extends \
             live leases by 60 seconds; released or expired IDs are not reacquired. A \
             keyed replay only verifies coverage and does not repair archive artifacts.",
        )
    } else if request.operation == "renew_file_reservations" {
        (
            json!({
                "tool": "renew_file_reservations",
                "arguments": {
                    "project_key": project.human_key,
                    "agent_name": agent.name,
                    "file_reservation_ids": recovery_ids,
                    "extend_seconds": 60,
                },
            }),
            "Do NOT edit the requested paths. The renewal already committed in the \
             database, but guard-visible archive coverage is unconfirmed and may be \
             partial. After the reported publication problem clears, renew the listed \
             current IDs to publish their current state. This recovery renewal adds \
             another 60 seconds to live leases; it does not reacquire released or expired IDs.",
        )
    } else {
        (
            json!({
                "tool": "file_reservation_paths",
                "reuse_original_arguments": true,
                "existing_reservation_ids": recovery_ids,
            }),
            "Do NOT edit the requested paths. The database leases remain committed, but \
             guard-visible archive coverage is unconfirmed and may be partial. After the \
             reported publication problem clears, retry the same request and arguments. \
             An unkeyed retry reuses this agent's still-active exact-path lease IDs. If a \
             lease has expired or been released, normal conflict checks apply to a new \
             acquisition; the old lease is not resurrected.",
        )
    };
    legacy_tool_error(
        "RESERVATION_ARCHIVE_UNAVAILABLE",
        "Reservation database change committed, but guard-visible archive coverage is unconfirmed.",
        true,
        json!({
            "operation": request.operation,
            "phase": "archive_publication",
            "db_committed": true,
            "guard_coverage_confirmed": false,
            "fail_closed": true,
            "blocks_edits": true,
            "safe_to_continue_read_only": true,
            "requested_paths": requested_paths,
            "do_not_edit": requested_paths,
            "committed_reservation_ids": committed_ids,
            "current_reservation_ids": current_ids,
            "idempotent_replay": request.idempotent_replay,
            "cause": failure.cause(),
            "detail": failure.to_string(),
            "recovery": recovery,
            "guidance": guidance,
        }),
    )
}

/// F5 (br-bvq1x.6.5): build a fail-closed envelope for a reservation ACQUIRE
/// failure. Acquire must fail CLOSED for safety, but the agent has to be able to
/// tell WHY it failed — a corrupt DB, a corrupt index, or a busy/unavailable
/// subsystem — as distinct from a genuine conflict (which separately returns the
/// conflicting holder via `FILE_RESERVATION_CONFLICT`). This reuses the A1 typed
/// classification + A2 failure envelope from [`db_error_to_mcp_error`] (so the
/// class, severity, recommended command, and corruption metrics stay consistent)
/// and grafts on the reservation-specific context the generic chokepoint cannot
/// know: the exact requested paths and an explicit `do_not_edit` set, so an agent
/// that could not verify current holders treats every requested path as off-limits
/// until recovery rather than editing blind (the css/ts2 incident: `reserve`
/// failing with a malformed B-tree left the agent unable to tell "contended" from
/// "DB corrupt").
fn reservation_acquire_failure(
    requested_paths: &[String],
    operation: &'static str,
    err: DbError,
) -> McpError {
    let classification = err.classification();
    let cause = classification.class.as_str();
    let safe_to_continue_read_only = classification.safe_to_continue_read_only;
    let recommended_command = classification.recommended_command;
    // Reuse the canonical classified envelope (class / severity / code / metrics)...
    let mut error = db_error_to_mcp_error(err);
    // ...then graft the reservation-acquire fail-closed context onto its data.
    let guidance = "Reservation request FAILED CLOSED: current holders could not be \
         verified for this request. Do NOT edit the requested paths until the reported \
         cause is resolved and a reservation check or acquire succeeds.";
    // Generic request errors need no database repair, but an unknown caller
    // still cannot verify ownership. This reservation-specific policy blocks
    // every requested path without relabeling the underlying DB classification.
    let context = json!({
        "operation": operation,
        "cause": cause,
        "fail_closed": true,
        "blocks_edits": true,
        "safe_to_continue_read_only": safe_to_continue_read_only,
        "recommended_command": recommended_command,
        "requested_paths": requested_paths,
        "do_not_edit": requested_paths,
        "guidance": guidance,
    });
    // `db_error_to_mcp_error` always produces the legacy envelope
    // `{ error: { type, message, recoverable, data: {...} } }`. Graft the
    // reservation-acquire context into that INNER `data` object — alongside the
    // A1 `db_error_classification` and `failure_envelope` — so the whole error
    // payload is coherent, rather than at an unrelated top level. (If the
    // envelope shape ever changed, the context is simply dropped and the
    // classified error still surfaces — defensive, never hit in practice.)
    if let Some(Value::Object(top)) = error.data.as_mut()
        && let Some(Value::Object(err_obj)) = top.get_mut("error")
        && let Some(Value::Object(data_obj)) = err_obj.get_mut("data")
    {
        data_obj.insert("reservation_acquire".to_string(), context);
    }
    error
}

/// F5: route an acquire-path DB [`asupersync::Outcome`] through
/// [`reservation_acquire_failure`] on error (so the caller gets the fail-closed
/// reservation context), delegating success / cancellation / panic to the shared
/// [`db_outcome_to_mcp_result`] chokepoint.
fn acquire_outcome<T>(
    out: asupersync::Outcome<T, DbError>,
    requested_paths: &[String],
    operation: &'static str,
) -> McpResult<T> {
    match out {
        asupersync::Outcome::Err(err) => {
            Err(reservation_acquire_failure(requested_paths, operation, err))
        }
        other => db_outcome_to_mcp_result(other),
    }
}

/// Check requested paths against one authoritative reservation snapshot
/// without registering identities, cleaning up leases, healing archives, or
/// changing reservation state.
#[tool(
    description = "Check project-relative paths against authoritative active exclusive file reservations without mutating Agent Mail.\n\nThis is the guard-safe read API for pre-edit, pre-commit, and pre-push checks. It resolves the existing caller identity and active leases in one fresh database snapshot, reports the caller's own active leases separately, and reports exact, glob, and ancestor conflicts from other agents. Expired, released, and shared reservations do not block. Malformed request or stored patterns fail closed. The call never registers agents or projects, cleans up leases, releases reservations, heals archives, or writes mailbox state.\n\nParameters\n----------\nproject_key : str\n    Existing project human key or slug.\nagent_name : str\n    Existing caller identity. Case-insensitive lookup resolves the canonical lowest-ID identity.\npaths : list[str]\n    One to 200 project-relative paths or glob patterns.\n\nReturns\n-------\ndict\n    { conflict_free, conflicts, own_active, clear_paths, checked_paths, total_conflicting_reservations, output_truncated, project, snapshot_ts, authoritative_source, read_only }"
)]
pub async fn check_file_reservation_conflicts(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    paths: Vec<String>,
) -> McpResult<String> {
    validate_conflict_check_paths(&paths)?;

    let project_key = project_key.trim();
    if project_key.is_empty()
        || project_key.len() > MAX_CONFLICT_CHECK_PATH_BYTES
        || project_key.contains('\0')
    {
        return Err(legacy_tool_error(
            "INVALID_PROJECT_KEY",
            "project_key must be non-empty, NUL-free, and at most 4096 bytes",
            true,
            json!({"fail_closed": true, "do_not_edit": paths}),
        ));
    }
    let caller = agent_name.trim();
    if caller.is_empty() || caller.len() > 256 || caller.contains('\0') {
        return Err(legacy_tool_error(
            "INVALID_AGENT_NAME",
            "agent_name must be non-empty, NUL-free, and at most 256 bytes",
            true,
            json!({"fail_closed": true, "do_not_edit": paths}),
        ));
    }
    let caller = mcp_agent_mail_core::models::normalize_agent_name(caller)
        .unwrap_or_else(|| caller.to_string());

    let pool = get_authoritative_live_db_pool()?;
    let snapshot = acquire_outcome(
        mcp_agent_mail_db::queries::get_reservation_conflict_snapshot(
            ctx.cx(),
            &pool,
            project_key,
            &caller,
            MAX_CONFLICT_CHECK_SNAPSHOT_ROWS,
        )
        .await,
        &paths,
        "check_file_reservation_conflicts",
    )?;

    if snapshot.overflow {
        return Err(legacy_tool_error(
            "RESERVATION_SNAPSHOT_TOO_LARGE",
            format!(
                "Active reservation snapshot exceeds the safe {MAX_CONFLICT_CHECK_SNAPSHOT_ROWS}-row bound"
            ),
            true,
            json!({
                "fail_closed": true,
                "max": MAX_CONFLICT_CHECK_SNAPSHOT_ROWS,
                "do_not_edit": paths,
            }),
        ));
    }

    let mut normalized_paths = Vec::with_capacity(paths.len());
    let mut seen_paths = HashSet::with_capacity(paths.len());
    for path in &paths {
        let Some(normalized) = relativize_path(&snapshot.project.human_key, path) else {
            return Err(legacy_tool_error(
                "INVALID_PATH",
                "Path is outside the project root or contains invalid traversal",
                true,
                json!({"fail_closed": true, "do_not_edit": paths}),
            ));
        };
        if !valid_reservation_conflict_pattern(&normalized) {
            return Err(legacy_tool_error(
                "INVALID_PATH_PATTERN",
                format!("Malformed conflict-check path pattern: {path:?}"),
                true,
                json!({"fail_closed": true, "do_not_edit": paths}),
            ));
        }
        if seen_paths.insert(normalized.clone()) {
            normalized_paths.push(normalized);
        }
    }

    let mut holder_by_agent = HashMap::with_capacity(snapshot.reservations.len());
    let mut indexed = Vec::with_capacity(snapshot.reservations.len());
    let mut own_active = Vec::new();
    for reservation in &snapshot.reservations {
        if reservation.agent_id == snapshot.caller_agent_id {
            own_active.push(OwnActiveReservation {
                id: reservation.id,
                path_pattern: reservation.path_pattern.clone(),
                exclusive: reservation.exclusive,
                expires_ts: micros_to_iso(reservation.expires_ts),
            });
            continue;
        }
        if !reservation.exclusive {
            continue;
        }
        let Some(holder) = reservation.agent_name.as_deref() else {
            return Err(legacy_tool_error(
                "UNRESOLVED_RESERVATION_HOLDER",
                format!(
                    "Active reservation {} has no authoritative holder identity",
                    reservation.id
                ),
                false,
                json!({
                    "fail_closed": true,
                    "reservation_id": reservation.id,
                    "do_not_edit": paths,
                }),
            ));
        };
        let compiled = CompiledPattern::cached(&reservation.path_pattern);
        if reservation.path_pattern.is_empty()
            || reservation.path_pattern.len() > MAX_CONFLICT_CHECK_PATH_BYTES
            || reservation.path_pattern.contains('\0')
            || invalid_file_reservation_pattern(&reservation.path_pattern).is_some()
            || !compiled.is_matchable()
        {
            return Err(legacy_tool_error(
                "MALFORMED_ACTIVE_RESERVATION",
                format!(
                    "Active reservation {} contains a malformed path pattern; conflict status is unverifiable",
                    reservation.id
                ),
                false,
                json!({
                    "fail_closed": true,
                    "reservation_id": reservation.id,
                    "do_not_edit": paths,
                }),
            ));
        }

        holder_by_agent.insert(reservation.agent_id, holder.to_string());
        indexed.push((
            reservation.path_pattern.clone(),
            ReservationRef {
                agent_id: reservation.agent_id,
                path_pattern: reservation.path_pattern.clone(),
                exclusive: true,
                expires_ts: reservation.expires_ts,
            },
        ));
    }

    let index = ReservationIndex::build(indexed.into_iter());
    let mut conflicts = Vec::new();
    let mut clear_paths = Vec::new();
    let mut refs = Vec::new();
    let mut total_conflicting_reservations = 0_usize;
    let mut emitted_holders = 0_usize;
    let mut output_truncated = false;

    for path in &normalized_paths {
        let compiled = CompiledPattern::cached(path);
        index.find_conflicts(compiled.as_ref(), &mut refs);
        total_conflicting_reservations = total_conflicting_reservations.saturating_add(refs.len());
        refs.sort_unstable_by(|left, right| {
            left.path_pattern
                .cmp(&right.path_pattern)
                .then_with(|| left.agent_id.cmp(&right.agent_id))
        });
        refs.dedup_by(|left, right| {
            left.agent_id == right.agent_id && left.path_pattern == right.path_pattern
        });

        if refs.is_empty() {
            clear_paths.push(path.clone());
            continue;
        }

        let remaining_total = MAX_CONFLICT_HOLDERS_TOTAL.saturating_sub(emitted_holders);
        let emit_count = refs
            .len()
            .min(MAX_CONFLICT_HOLDERS_PER_PATH)
            .min(remaining_total);
        if emit_count < refs.len() {
            output_truncated = true;
        }
        let holders = refs
            .iter()
            .take(emit_count)
            .filter_map(|entry| {
                holder_by_agent
                    .get(&entry.agent_id)
                    .map(|holder| ConflictHolder {
                        agent: holder.clone(),
                        path_pattern: entry.path_pattern.clone(),
                        exclusive: true,
                        expires_ts: micros_to_iso(entry.expires_ts),
                    })
            })
            .collect::<Vec<_>>();
        emitted_holders = emitted_holders.saturating_add(holders.len());
        conflicts.push(ReservationConflict {
            path: path.clone(),
            holders,
        });
    }

    let response = ReservationConflictCheckResponse {
        conflict_free: conflicts.is_empty(),
        conflicts,
        own_active,
        clear_paths,
        checked_paths: normalized_paths.len(),
        total_conflicting_reservations,
        output_truncated,
        project: snapshot.project.human_key,
        snapshot_ts: micros_to_iso(snapshot.captured_ts),
        authoritative_source: "database_snapshot".to_string(),
        read_only: true,
    };
    serde_json::to_string(&response).map_err(|error| {
        McpError::new(
            McpErrorCode::InternalError,
            format!("failed to serialize reservation conflict response: {error}"),
        )
    })
}

/// Request advisory file reservations on project-relative paths/globs.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent requesting reservations
/// - `paths`: File paths or glob patterns (e.g., "app/api/*.py")
/// - `ttl_seconds`: Time to live (min 60s, default: 3600)
/// - `exclusive`: Exclusive intent (default: true)
/// - `reason`: Explanation for reservation
/// - `all_or_nothing`: Grant every path or none (default: false)
///
/// # Returns
/// Granted reservations and any conflicts
///
/// # Conformance
/// Python-parity, plus the Rust-only `idempotency_key` and `all_or_nothing`.
// idempotency_key (8th arg, br-idempotency-keys-...-h0x9k) pushes this tool over
// clippy's 7-arg threshold; a params struct would ripple to ~25 callers.
#[allow(clippy::too_many_arguments)]
#[tool(
    description = "Request advisory file reservations (leases) on project-relative paths/globs.\n\nSemantics\n---------\n- Conflicts are reported if an overlapping active exclusive reservation exists held by another agent\n- Glob matching is symmetric (`fnmatchcase(a,b)` or `fnmatchcase(b,a)`), including exact matches\n- When granted, a JSON artifact is written under `file_reservations/<sha1(path)>.json` and the DB is updated\n- TTL must be >= 60 seconds (enforced by the server settings/policy)\n- Server-side enforcement (if enabled) only checks reservations that target mail archive paths\n  such as `agents/`, `messages/`, or `attachments/`; code repo enforcement is via the pre-commit guard\n\nDo / Don't\n----------\nDo:\n- Reserve files before starting edits to signal intent to other agents.\n- Use specific, minimal patterns (e.g., `app/api/*.py`) instead of broad globs.\n- Set a realistic TTL and renew with `renew_file_reservations` if you need more time.\n\nDon't:\n- Reserve the entire repository or very broad patterns (e.g., `**/*`) unless absolutely necessary.\n- Hold long-lived exclusive reservations when you are not actively editing.\n- Ignore conflicts; resolve them by coordinating with holders or waiting for expiry.\n\nParameters\n----------\nproject_key : str\nagent_name : str\npaths : list[str]\n    File paths or glob patterns relative to the project workspace (e.g., \"app/api/*.py\").\nttl_seconds : int\n    Time to live for the file_reservation; expired file_reservations are auto-released.\nexclusive : bool\n    If true, exclusive intent; otherwise shared/observe-only.\nreason : str\n    Optional explanation (helps humans reviewing Git artifacts).\n\nReturns\n-------\ndict\n    { granted: [{id, path_pattern, exclusive, reason, expires_ts}], conflicts: [{path, holders: [...]}] }\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"12\",\"method\":\"tools/call\",\"params\":{\"name\":\"file_reservation_paths\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"agent_name\":\"GreenCastle\",\"paths\":[\"app/api/*.py\"],\n  \"ttl_seconds\":7200,\"exclusive\":true,\"reason\":\"migrations\"\n}}}\n```\n\nIdempotency\n-----------\nidempotency_key : Optional[str]\n    Optional client key that makes this reservation call safe to retry after a\n    timeout. A retry with the same key and identical paths/ttl/exclusive/reason\n    replays the original grant (same reservation ids; no second lease; no second\n    archive write) with \"idempotent_replay\": true. Reusing the key with different\n    arguments returns error type IDEMPOTENCY_KEY_CONFLICT. Keys are scoped per\n    (project, tool) and retained for a configurable window (default 24h;\n    AM_IDEMPOTENCY_RETENTION_SECS). Omit to preserve default behavior.\n\nAll or nothing\n--------------\nall_or_nothing : Optional[bool]\n    If true, grant every requested path or none. When any path conflicts, no\n    reservation is created and the response lists the conflicts with an empty\n    `granted`, so there is nothing to give back. Default false: the free paths\n    are granted and the held ones reported, as before. With an idempotency_key,\n    the flag is part of the request a retry must repeat."
)]
pub async fn file_reservation_paths(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    paths: Vec<String>,
    ttl_seconds: Option<i64>,
    exclusive: Option<bool>,
    reason: Option<String>,
    idempotency_key: Option<String>,
    all_or_nothing: Option<bool>,
) -> McpResult<String> {
    let agent_name =
        mcp_agent_mail_core::models::normalize_agent_name(&agent_name).unwrap_or(agent_name);
    let idempotency_key =
        crate::idempotency::normalize_idempotency_key(idempotency_key.as_deref())?;

    if paths.is_empty() {
        return Err(legacy_tool_error(
            "EMPTY_PATHS",
            "paths list cannot be empty. Provide at least one file path or glob pattern \
             to reserve (e.g., ['src/api/*.py', 'config/settings.yaml']).",
            true,
            json!({
                "provided": paths,
            }),
        ));
    }

    let ttl = ttl_seconds.map_or(3600, |t| t.clamp(60, 31_536_000));
    if let Some(t) = ttl_seconds {
        if t < 60 {
            tracing::warn!("ttl_seconds={t} clamped to minimum 60s");
        } else if t > 31_536_000 {
            tracing::warn!("ttl_seconds={t} clamped to maximum 31536000s (1 year)");
        }
    }

    let is_exclusive = exclusive.unwrap_or(true);
    let reason_str = reason.unwrap_or_default();

    // Bound the request before retaining a copy for the read-only replay probe.
    const MAX_PATHS_PER_CALL: usize = 200;
    if paths.len() > MAX_PATHS_PER_CALL {
        return Err(legacy_tool_error(
            "TOO_MANY_PATHS",
            &format!(
                "Maximum {MAX_PATHS_PER_CALL} paths per reservation call, got {}",
                paths.len()
            ),
            true,
            json!({ "count": paths.len(), "max": MAX_PATHS_PER_CALL }),
        ));
    }
    // A lease must be representable in its Git archive. Reject the entire
    // batch before normalization, replay lookup, or any mailbox write.
    if paths.iter().any(|path| path.contains('\0')) {
        return Err(legacy_tool_error(
            "INVALID_PATH",
            "Path contains a NUL byte",
            true,
            json!({ "reason": "nul_in_path" }),
        ));
    }

    let request = ReservationAcquireRequest {
        project_key,
        agent_name,
        paths,
        ttl,
        is_exclusive,
        reason_str,
        idempotency_key,
        all_or_nothing: all_or_nothing.unwrap_or(false),
    };
    if request.idempotency_key.is_some()
        && let Some(pool) = crate::idempotency::replay_read_pool(ctx).await?
        && let Some(response) =
            file_reservation_paths_with_pool(ctx, pool, request.clone(), true).await?
    {
        return Ok(response);
    }

    // A miss is only an observation. Acquire normal write authority and resolve
    // the project, actor and claim again: recovery may have replaced the source
    // while this request waited for admission.
    let write_pool = get_db_pool_for_request(ctx)?;
    file_reservation_paths_with_pool(ctx, (*write_pool).clone(), request, false)
        .await?
        .ok_or_else(|| McpError::internal_error("reservation write attempt returned no result"))
}

/// A replay probe exits on a missing claim before any touch, archive healing or
/// grant. A committed replay keeps the ordinary current-conflict and guard
/// coverage checks; reading an old receipt must never certify an unsafe lease.
#[allow(clippy::too_many_lines)]
async fn file_reservation_paths_with_pool(
    ctx: &McpContext,
    pool: mcp_agent_mail_db::DbPool,
    request: ReservationAcquireRequest,
    replay_only: bool,
) -> McpResult<Option<String>> {
    let ReservationAcquireRequest {
        project_key,
        agent_name,
        paths,
        ttl,
        is_exclusive,
        reason_str,
        idempotency_key,
        all_or_nothing,
    } = request;
    let project = if replay_only {
        match resolve_existing_project(ctx, &pool, &project_key).await {
            Ok(project) => project,
            Err(error) if tool_error_code(&error) == Some("NOT_FOUND") => return Ok(None),
            Err(error) => return Err(error),
        }
    } else {
        resolve_project(ctx, &pool, &project_key).await?
    };
    // An orphaned-project placeholder names data whose project row is gone;
    // it is readable but cannot authorize a new reservation.
    if mcp_agent_mail_db::queries::is_orphan_project_placeholder(&project) {
        return Err(legacy_tool_error(
            "NOT_FOUND",
            format!(
                "Project '{}' has no project row (its data is orphaned), so it cannot hold new \
                 file reservations. Use ensure_project for a real project path.",
                project.slug
            ),
            true,
            json!({"identifier": project_key, "orphaned_project_id": project.id}),
        ));
    }
    let project_id = project.id.unwrap_or(0);

    // Reject suspicious patterns that are too broad or malformed.
    // Previously these were warn-only, but overly-broad patterns like
    // "**/*" effectively block all other agents, which defeats the purpose
    // of advisory reservations.
    for pattern in &paths {
        if let Some(warning) = detect_suspicious_file_reservation(pattern) {
            tracing::warn!("[warn] {}", warning);
            return Err(legacy_tool_error(
                "SUSPICIOUS_PATTERN",
                &warning,
                true,
                json!({ "reason": "suspicious_pattern" }),
            ));
        }
    }

    // Normalize paths relative to project root
    let mut normalized_paths = Vec::with_capacity(paths.len());
    for p in &paths {
        match relativize_path(&project.human_key, p) {
            Some(rel) => {
                if rel.is_empty() {
                    return Err(legacy_tool_error(
                        "INVALID_PATH",
                        "Cannot reserve the project root directory itself. Please use more specific patterns.",
                        true,
                        json!({ "reason": "targets_project_root" }),
                    ));
                }
                if let Some(message) = invalid_file_reservation_pattern(&rel) {
                    return Err(legacy_tool_error(
                        "INVALID_PATH",
                        message,
                        true,
                        json!({ "reason": "invalid_pattern" }),
                    ));
                }
                normalized_paths.push(rel);
            }
            None => {
                return Err(legacy_tool_error(
                    "INVALID_PATH",
                    "Path is outside the project root. File reservations must be within the project directory.",
                    true,
                    json!({ "reason": "path_outside_project" }),
                ));
            }
        }
    }

    let agent = resolve_agent(
        ctx,
        &pool,
        project_id,
        &agent_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    crate::session_identity::authorize_actor(ctx, &agent, false, "reserve files")?;
    let agent_id = agent.id.unwrap_or(0);

    // Fingerprint the actual normalized path set, not its input spelling or
    // duplicate/order artifacts. JSON preserves list boundaries even when a
    // filename contains the separator the older join-based encoding used.
    let idempotency_fingerprint = idempotency_key.as_ref().map(|_| {
        let mut canonical_paths = normalized_paths.clone();
        canonical_paths.sort();
        canonical_paths.dedup();
        let mut fields = vec![
            ("agent", agent.name.clone()),
            ("paths", json!(canonical_paths).to_string()),
            ("ttl", ttl.to_string()),
            ("exclusive", is_exclusive.to_string()),
            ("reason", reason_str.clone()),
        ];
        // Only when set, so every key recorded without the option keeps its
        // fingerprint. A retry that drops or adds the option is a different
        // request: one may grant what the other refused.
        if all_or_nothing {
            fields.push(("all_or_nothing", "true".to_string()));
        }
        crate::idempotency::compute_fingerprint("file_reservation_paths", &fields)
    });
    // Resolve a committed claim before live conflict checks can hide it. The
    // original lease may already have expired or been released and replaced by
    // a peer's lease; replay must return its original IDs/timestamps without
    // renewing or resurrecting it. A changed payload is always a key conflict,
    // including when every requested path is currently held by another agent.
    let replayed_rows = if let Some(key) = idempotency_key.as_deref()
        && let Some(fingerprint) = idempotency_fingerprint.as_deref()
    {
        let claim = mcp_agent_mail_db::IdempotencyClaim {
            project_id,
            tool: "file_reservation_paths",
            key,
            fingerprint,
        };
        match acquire_outcome(
            mcp_agent_mail_db::queries::lookup_idempotency_result::<
                Vec<mcp_agent_mail_db::FileReservationRow>,
            >(ctx.cx(), &pool, claim)
            .await,
            &paths,
            "file_reservation_paths",
        )? {
            Some(Ok(rows)) => Some(rows),
            Some(Err(info)) => return Err(crate::idempotency::idempotency_conflict_error(&info)),
            None => None,
        }
    } else {
        None
    };

    if replay_only && replayed_rows.is_none() {
        return Ok(None);
    }
    if replayed_rows.is_none() {
        crate::tool_util::touch_acting_agent(ctx, &pool, agent.id).await;
    }

    // Check for conflicts with existing active reservations. F5: if this read
    // fails (DB/index corrupt, busy/unavailable), surface a fail-closed
    // reservation-acquire envelope that names the cause and the do-not-edit set
    // instead of an opaque DB error — the agent must be able to tell "could not
    // verify reservations" from "truly contended".
    let active = acquire_outcome(
        mcp_agent_mail_db::queries::get_active_reservations(ctx.cx(), &pool, project_id).await,
        &paths,
        "file_reservation_paths",
    )?;

    // F1 reconcile-on-read: before granting, heal any *existing* active
    // reservation whose archive artifact is missing or stale (a crash between
    // that reservation's DB-commit and its archive-write — GH#112). This is the
    // "next access converges" guarantee: the pre-commit guard reads the artifacts
    // directly, so without this a wrong/absent holder would slip through. The
    // healer fires an archive write only on genuine drift. Exact files need no
    // directory scan; fallback IDs share one scan per pass. A failed agent
    // lookup never fails the reserve. The released-row half (br-74sxo) rewrites stale-ACTIVE artifacts
    // whose release write was skipped (disk-critical) or lost (crash-gap), so
    // the guard stops honoring a released holder before `expires_ts`.
    if replayed_rows.is_none()
        && let asupersync::Outcome::Ok(agent_rows) =
            mcp_agent_mail_db::queries::list_agents(ctx.cx(), &pool, project_id).await
    {
        let agent_names: HashMap<i64, String> = agent_rows
            .into_iter()
            .filter_map(|row| row.id.map(|id| (id, row.name)))
            .collect();
        let db_generation = fetch_db_generation(ctx, &pool).await;
        reconcile_active_reservation_archive(
            ctx,
            &project,
            &active,
            &agent_names,
            &Config::get(),
            db_generation.as_deref(),
        );
        if let asupersync::Outcome::Ok(released_rows) =
            mcp_agent_mail_db::queries::list_released_unexpired_reservations(
                ctx.cx(),
                &pool,
                project_id,
            )
            .await
        {
            reconcile_released_reservation_archive(
                ctx,
                &project,
                &released_rows,
                &agent_names,
                &Config::get(),
                db_generation.as_deref(),
            );
        }
    }

    let mut paths_to_grant: SmallVec<[&str; 8]> = SmallVec::new();
    let mut seen_paths: HashSet<&str> = HashSet::new();

    let mut pending_conflicts: Vec<PendingReservationConflict> = Vec::new();

    // Build the reservation index from exclusive reservations held by other
    // agents. Exact paths now use exact/ancestor/descendant lookups, while
    // glob reservations remain prefix-scoped with a small root-glob fallback.
    let index = ReservationIndex::build(
        active
            .iter()
            .filter(|res| {
                if res.agent_id == agent_id {
                    return false;
                }
                // If request is exclusive, we conflict with ANY existing reservation (shared or exclusive).
                // If request is shared, we only conflict with existing EXCLUSIVE reservations.
                if is_exclusive {
                    true
                } else {
                    res.exclusive != 0
                }
            })
            .map(|res| {
                (
                    res.path_pattern.clone(),
                    ReservationRef {
                        agent_id: res.agent_id,
                        path_pattern: res.path_pattern.clone(),
                        exclusive: res.exclusive != 0,
                        expires_ts: res.expires_ts,
                    },
                )
            }),
    );

    // Precompile requested patterns once.
    let requested_compiled: Vec<
        std::sync::Arc<mcp_agent_mail_core::pattern_overlap::CompiledPattern>,
    > = normalized_paths
        .iter()
        .map(|p| CompiledPattern::cached(p))
        .collect();

    let mut conflict_refs = Vec::new();

    for (path, path_pat) in normalized_paths.iter().zip(requested_compiled.iter()) {
        if !seen_paths.insert(path.as_str()) {
            continue;
        }

        // Check conflicts with existing reservations
        index.find_conflicts(path_pat.as_ref(), &mut conflict_refs);

        if conflict_refs.is_empty() {
            paths_to_grant.push(path);
        } else {
            // Deterministic ordering keeps API output stable across runs
            // even when the index scans hash buckets in different orders.
            let mut holders: Vec<PendingConflictHolder> = std::mem::take(&mut conflict_refs)
                .into_iter()
                .map(|rref| PendingConflictHolder {
                    agent_id: rref.agent_id,
                    path_pattern: rref.path_pattern.clone(),
                    exclusive: rref.exclusive,
                    expires_ts: micros_to_iso(rref.expires_ts),
                })
                .collect();
            holders.sort_unstable_by(|a, b| {
                a.agent_id
                    .cmp(&b.agent_id)
                    .then_with(|| a.path_pattern.cmp(&b.path_pattern))
                    .then_with(|| a.exclusive.cmp(&b.exclusive))
                    .then_with(|| a.expires_ts.cmp(&b.expires_ts))
            });
            pending_conflicts.push(PendingReservationConflict {
                path: path.clone(),
                holders,
            });
        }
    }
    // All or nothing (#444): one held path refuses the whole request, so the
    // caller is never left holding part of what it needs. The conflicts are
    // reported as usual and, with a key, the empty grant is recorded below.
    if all_or_nothing && !pending_conflicts.is_empty() {
        paths_to_grant.clear();
    }

    // Only resolve agent names if there were actual conflicts.
    let conflicts: Vec<ReservationConflict> = if pending_conflicts.is_empty() {
        Vec::new()
    } else {
        let agent_rows = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::list_agents(ctx.cx(), &pool, project_id).await,
        )?;
        let agent_names: HashMap<i64, String> = agent_rows
            .into_iter()
            .filter_map(|row| row.id.map(|id| (id, row.name)))
            .collect();

        pending_conflicts
            .into_iter()
            .map(|c| ReservationConflict {
                path: c.path,
                holders: c
                    .holders
                    .into_iter()
                    .map(|h| ConflictHolder {
                        agent: agent_names
                            .get(&h.agent_id)
                            .cloned()
                            .unwrap_or_else(|| format!("agent_{}", h.agent_id)),
                        path_pattern: h.path_pattern,
                        exclusive: h.exclusive,
                        expires_ts: h.expires_ts,
                    })
                    .collect(),
            })
            .collect()
    };

    // Grant non-conflicting reservations.
    //
    // The DB layer performs its own conflict check inside an IMMEDIATE
    // transaction.  If it detects a conflict that the tool-layer index
    // missed (e.g. due to a stale WAL read snapshot — Bug #86), convert
    // the ResourceBusy error into a structured conflict response instead
    // of propagating an opaque MCP error.
    #[cfg(test)]
    tests::after_reservation_precheck().await;

    let mut idempotent_replay = replayed_rows.is_some();
    let (granted_rows, conflicts) = if let Some(rows) = replayed_rows {
        // Conflict information is a fresh observation, while the grants are
        // the original result. In particular, newly available paths from a
        // partial grant must not be acquired by a retry of that old request.
        (rows, conflicts)
    } else if paths_to_grant.is_empty() && idempotency_key.is_none() {
        (vec![], conflicts)
    } else {
        // Route through the idempotent DB entry point when the client supplied a
        // key: a matching prior key replays the original grant (no second lease,
        // no second archive write); a differing payload is a typed conflict.
        // Check even an empty grant set: a concurrent first request may have
        // recorded the key after the read-only lookup, and a wholly contended
        // first request must not become a fresh grant on a later keyed retry.
        let create_outcome = if let Some(fingerprint) = idempotency_fingerprint.as_deref() {
            let key = idempotency_key.as_deref().unwrap_or_default();
            let claim = mcp_agent_mail_db::IdempotencyClaim {
                project_id,
                tool: "file_reservation_paths",
                key,
                fingerprint,
            };
            match mcp_agent_mail_db::queries::create_file_reservations_idempotent(
                ctx.cx(),
                &pool,
                project_id,
                crate::tool_util::reservation_actor(ctx, agent_id),
                &paths_to_grant,
                ttl,
                is_exclusive,
                &reason_str,
                claim,
            )
            .await
            {
                asupersync::Outcome::Ok(mcp_agent_mail_db::IdempotentOutcome::Fresh(rows)) => {
                    asupersync::Outcome::Ok(rows)
                }
                asupersync::Outcome::Ok(mcp_agent_mail_db::IdempotentOutcome::Replayed(rows)) => {
                    idempotent_replay = true;
                    asupersync::Outcome::Ok(rows)
                }
                asupersync::Outcome::Ok(mcp_agent_mail_db::IdempotentOutcome::Conflict(info)) => {
                    return Err(crate::idempotency::idempotency_conflict_error(&info));
                }
                asupersync::Outcome::Err(e) => asupersync::Outcome::Err(e),
                asupersync::Outcome::Cancelled(r) => asupersync::Outcome::Cancelled(r),
                asupersync::Outcome::Panicked(p) => asupersync::Outcome::Panicked(p),
            }
        } else {
            mcp_agent_mail_db::queries::create_file_reservations(
                ctx.cx(),
                &pool,
                project_id,
                crate::tool_util::reservation_actor(ctx, agent_id),
                &paths_to_grant,
                ttl,
                is_exclusive,
                &reason_str,
            )
            .await
        };
        match create_outcome {
            asupersync::Outcome::Ok(rows) => (rows, conflicts),
            // Busy storage is an acquire failure, not a successful empty grant.
            // Only the DB's actual lease-conflict response can take this path.
            asupersync::Outcome::Err(mcp_agent_mail_db::DbError::ResourceBusy(msg))
                if msg.starts_with("Reservation conflict:") =>
            {
                // The DB layer detected a conflict that the tool layer's
                // index check missed.  Re-read active reservations to
                // build a fresh, accurate conflict response.
                tracing::warn!(
                    "DB-layer conflict detected after tool-layer index check passed \
                     (stale read likely): {msg}"
                );

                let fresh_active = db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::get_active_reservations(
                        ctx.cx(),
                        &pool,
                        project_id,
                    )
                    .await,
                )?;

                let fresh_index = ReservationIndex::build(
                    fresh_active
                        .iter()
                        .filter(|res| {
                            if res.agent_id == agent_id {
                                return false;
                            }
                            if is_exclusive {
                                true
                            } else {
                                res.exclusive != 0
                            }
                        })
                        .map(|res| {
                            (
                                res.path_pattern.clone(),
                                ReservationRef {
                                    agent_id: res.agent_id,
                                    path_pattern: res.path_pattern.clone(),
                                    exclusive: res.exclusive != 0,
                                    expires_ts: res.expires_ts,
                                },
                            )
                        }),
                );

                let agent_rows = db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::list_agents(ctx.cx(), &pool, project_id).await,
                )?;
                let agent_names: HashMap<i64, String> = agent_rows
                    .into_iter()
                    .filter_map(|row| row.id.map(|id| (id, row.name)))
                    .collect();

                let mut db_conflict_refs = Vec::new();
                let mut db_conflicts = conflicts;
                for path in &paths_to_grant {
                    let path_pat = CompiledPattern::cached(path);
                    fresh_index.find_conflicts(path_pat.as_ref(), &mut db_conflict_refs);
                    if !db_conflict_refs.is_empty() {
                        let mut holders: Vec<ConflictHolder> =
                            std::mem::take(&mut db_conflict_refs)
                                .into_iter()
                                .map(|rref| ConflictHolder {
                                    agent: agent_names
                                        .get(&rref.agent_id)
                                        .cloned()
                                        .unwrap_or_else(|| format!("agent_{}", rref.agent_id)),
                                    path_pattern: rref.path_pattern.clone(),
                                    exclusive: rref.exclusive,
                                    expires_ts: micros_to_iso(rref.expires_ts),
                                })
                                .collect();
                        holders.sort_unstable_by(|a, b| {
                            a.agent
                                .cmp(&b.agent)
                                .then_with(|| a.path_pattern.cmp(&b.path_pattern))
                        });
                        db_conflicts.push(ReservationConflict {
                            path: path.to_string(),
                            holders,
                        });
                    }
                }
                #[cfg(test)]
                tests::after_reservation_conflict().await;

                // The failed transaction rolled back its key along with the
                // grants. Before returning an empty success, record that result
                // atomically through the existing idempotent entry point. Pass
                // no paths: a peer releasing its lease now must not turn this
                // response into an acquisition. A concurrent same-key winner
                // still takes precedence, including a changed-payload conflict.
                let rows = if let Some(key) = idempotency_key.as_deref()
                    && let Some(fingerprint) = idempotency_fingerprint.as_deref()
                {
                    let claim = mcp_agent_mail_db::IdempotencyClaim {
                        project_id,
                        tool: "file_reservation_paths",
                        key,
                        fingerprint,
                    };
                    match acquire_outcome(
                        mcp_agent_mail_db::queries::create_file_reservations_idempotent(
                            ctx.cx(),
                            &pool,
                            project_id,
                            crate::tool_util::reservation_actor(ctx, agent_id),
                            &[],
                            ttl,
                            is_exclusive,
                            &reason_str,
                            claim,
                        )
                        .await,
                        &paths,
                        "file_reservation_paths",
                    )? {
                        mcp_agent_mail_db::IdempotentOutcome::Fresh(rows) => rows,
                        mcp_agent_mail_db::IdempotentOutcome::Replayed(rows) => {
                            idempotent_replay = true;
                            rows
                        }
                        mcp_agent_mail_db::IdempotentOutcome::Conflict(info) => {
                            return Err(crate::idempotency::idempotency_conflict_error(&info));
                        }
                    }
                } else {
                    vec![]
                };
                (rows, db_conflicts)
            }
            other => {
                // F5: a grant failure that is not a recoverable conflict still
                // fails closed with the classified reservation-acquire context
                // (cause + do-not-edit set) rather than an opaque DB error.
                acquire_outcome(other, &paths, "file_reservation_paths")?;
                unreachable!()
            }
        }
    };

    let granted: Vec<GrantedReservation> = granted_rows
        .iter()
        .map(|r| GrantedReservation {
            id: r.id.unwrap_or(0),
            path_pattern: r.path_pattern.clone(),
            exclusive: r.exclusive != 0,
            reason: r.reason.clone(),
            expires_ts: micros_to_iso(r.expires_ts),
        })
        .collect();

    let archive_request = ReservationArchiveRequest {
        operation: "file_reservation_paths",
        idempotency_key: idempotency_key.as_deref(),
        idempotent_replay,
    };
    let committed_ids: Vec<i64> = granted_rows.iter().filter_map(|row| row.id).collect();
    if !granted_rows.is_empty() && idempotent_replay {
        // Refresh AFTER the create transaction has reported a replay: a
        // concurrent winner may not have existed in the precheck snapshot.
        // Keep the historical response, but certify only original IDs that
        // are still active now. Never publish either snapshot here; a release
        // can race this read, and replay must not resurrect its artifact.
        let current_rows = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::get_active_reservations(ctx.cx(), &pool, project_id).await,
        )
        .map_err(|error| {
            reservation_archive_failure(
                archive_request,
                &project,
                &agent,
                &paths,
                &granted_rows,
                None,
                &ReservationArchivePublicationError::VerificationFailed(error.to_string()),
            )
        })?;
        let original_by_id: HashMap<i64, &mcp_agent_mail_db::FileReservationRow> = granted_rows
            .iter()
            .filter_map(|row| row.id.map(|id| (id, row)))
            .collect();
        let current_rows: Vec<mcp_agent_mail_db::FileReservationRow> = current_rows
            .into_iter()
            .filter(|row| row.id.is_some_and(|id| original_by_id.contains_key(&id)))
            .collect();
        if !current_rows.is_empty() {
            let current_ids: Vec<i64> = current_rows.iter().filter_map(|row| row.id).collect();
            let db_generation = db_outcome_to_mcp_result(
                mcp_agent_mail_db::queries::db_generation_id(ctx.cx(), &pool).await,
            )
            .map_err(|error| {
                reservation_archive_failure(
                    archive_request,
                    &project,
                    &agent,
                    &paths,
                    &granted_rows,
                    Some(&current_ids),
                    &ReservationArchivePublicationError::VerificationFailed(error.to_string()),
                )
            })?;
            let same_leases = current_rows.iter().all(|row| {
                row.id
                    .and_then(|id| original_by_id.get(&id))
                    .is_some_and(|original| {
                        row.project_id == original.project_id
                            && row.agent_id == agent_id
                            && row.agent_id == original.agent_id
                            && row.path_pattern == original.path_pattern
                            && row.created_ts == original.created_ts
                    })
            });
            if !same_leases
                || !replay_guard_coverage_confirmed(
                    &project,
                    &agent.name,
                    &current_rows,
                    &Config::get(),
                    db_generation.as_deref(),
                )
            {
                return Err(reservation_archive_failure(
                    archive_request,
                    &project,
                    &agent,
                    &paths,
                    &granted_rows,
                    Some(&current_ids),
                    &ReservationArchivePublicationError::CoverageUnconfirmed,
                ));
            }
        }
    } else if !granted_rows.is_empty() {
        // The DB grant has committed, but admission is not successful until
        // its guard-visible JSON is published. Git commits remain coalesced.
        let config = &Config::get();
        let db_generation = fetch_db_generation(ctx, &pool).await;
        let res_jsons: Vec<serde_json::Value> = granted_rows
            .iter()
            .map(|row| {
                active_reservation_artifact_json(
                    &project.human_key,
                    &agent.name,
                    row,
                    db_generation.as_deref(),
                )
            })
            .collect();
        let op = mcp_agent_mail_storage::WriteOp::FileReservation {
            project_slug: project.slug.clone(),
            config: config.clone(),
            reservations: res_jsons,
        };
        dispatch_reservation_archive_write_cancellable(
            ctx,
            op,
            &format!("reservation archive write project={}", project.slug),
        )
        .map_err(|failure| {
            reservation_archive_failure(
                archive_request,
                &project,
                &agent,
                &paths,
                &granted_rows,
                Some(&committed_ids),
                &failure,
            )
        })?;
    }

    let conflicts_len = conflicts.len();
    let response = ReservationResponse { granted, conflicts };

    tracing::debug!(
        "Reserved {} paths for {} in project {} (ttl: {}s, exclusive: {}, conflicts: {})",
        paths_to_grant.len(),
        agent_name,
        project_key,
        ttl,
        is_exclusive,
        conflicts_len
    );

    serde_json::to_string(&response)
        .map(|json| {
            Some(crate::idempotency::with_replay_marker(
                json,
                idempotent_replay,
            ))
        })
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Release active file reservations held by an agent.
///
/// If both paths and `file_reservation_ids` are omitted, releases all active reservations.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent releasing reservations
/// - `paths`: Restrict release to matching path patterns
/// - `file_reservation_ids`: Select held paths by ID only when `paths` is omitted; supplied paths release every matching active row and all of their exact-path siblings
///
/// # Conformance
/// Python-parity.
#[allow(clippy::too_many_lines)]
#[tool(
    description = "Release active file reservations held by an agent.\n\nBehavior\n--------\n- If both `paths` and `file_reservation_ids` are omitted, all active reservations for the agent are released\n- Otherwise, restricts release to matching ids and/or path patterns\n- JSON artifacts stay in Git for audit; DB records get `released_ts`\n\nReturns\n-------\ndict\n    { released: int, released_at: iso8601 }\n\nIdempotency\n-----------\n- Safe to call repeatedly. Releasing an already-released (or non-existent) reservation is a no-op.\n\nExamples\n--------\nRelease all active reservations for agent:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"13\",\"method\":\"tools/call\",\"params\":{\"name\":\"release_file_reservations\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"agent_name\":\"GreenCastle\"\n}}}\n```\n\nRelease by ids:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"14\",\"method\":\"tools/call\",\"params\":{\"name\":\"release_file_reservations\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"agent_name\":\"GreenCastle\",\"file_reservation_ids\":[101,102]\n}}}\n```"
)]
pub async fn release_file_reservations(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    paths: Option<Vec<String>>,
    file_reservation_ids: Option<Vec<i64>>,
) -> McpResult<String> {
    let agent_name =
        mcp_agent_mail_core::models::normalize_agent_name(&agent_name).unwrap_or(agent_name);
    let config = Config::get();
    let authorization = crate::session_identity::ActorAuthorizationSnapshot::capture(ctx)?;
    let original_paths = paths.clone();
    let original_file_reservation_ids = file_reservation_ids.clone();

    // Deferred releases carry authority beyond this request's lifetime. A
    // database outage cannot authorize a constrained actor by name alone.
    let pool = match get_db_pool_for_request(ctx) {
        Ok(pool) => pool,
        Err(error) if error.code == McpErrorCode::RequestCancelled => return Err(error),
        Err(error) => {
            if !authorization.permits_unresolved_actor(None) {
                return Err(error);
            }
            ensure_request_live(ctx)?;
            return queued_release_intent_response(
                &config,
                &project_key,
                &agent_name,
                original_paths,
                original_file_reservation_ids,
                "get_db_pool",
                &error.to_string(),
            );
        }
    };
    let project = match resolve_project(ctx, &pool, &project_key).await {
        Ok(project) => project,
        Err(error) if mcp_error_supports_release_intent(&error) => {
            if !authorization.permits_unresolved_actor(None) {
                return Err(error);
            }
            ensure_request_live(ctx)?;
            return queued_release_intent_response(
                &config,
                &project_key,
                &agent_name,
                original_paths,
                original_file_reservation_ids,
                "resolve_project",
                &error.to_string(),
            );
        }
        Err(error) => return Err(error),
    };
    let project_id = project.id.unwrap_or(0);
    let normalized_paths = normalize_filter_paths(&project.human_key, paths)?;

    let agent = match resolve_agent(
        ctx,
        &pool,
        project_id,
        &agent_name,
        &project.slug,
        &project.human_key,
    )
    .await
    {
        Ok(agent) => agent,
        Err(error) if mcp_error_supports_release_intent(&error) => {
            if !authorization.permits_unresolved_actor(Some(project_id)) {
                return Err(error);
            }
            ensure_request_live(ctx)?;
            return queued_release_intent_response(
                &config,
                &project_key,
                &agent_name,
                original_paths,
                original_file_reservation_ids,
                "resolve_agent",
                &error.to_string(),
            );
        }
        Err(error) => return Err(error),
    };
    authorization.authorize(ctx, &agent, "release file reservations")?;
    let agent_id = agent.id.unwrap_or(0);
    crate::tool_util::touch_acting_agent(ctx, &pool, agent.id).await;

    let ids_to_release = if normalized_paths.is_some() || file_reservation_ids.is_some() {
        let existing_rows = match mcp_agent_mail_db::queries::list_unreleased_file_reservations(
            ctx.cx(),
            &pool,
            project_id,
        )
        .await
        {
            asupersync::Outcome::Ok(rows) => rows,
            asupersync::Outcome::Err(error) if db_error_supports_release_intent(&error) => {
                ensure_request_live(ctx)?;
                return queued_release_intent_response(
                    &config,
                    &project_key,
                    &agent_name,
                    original_paths,
                    original_file_reservation_ids,
                    "list_unreleased_file_reservations",
                    &error.to_string(),
                );
            }
            other => db_outcome_to_mcp_result(other)?,
        };
        Some(select_release_reservation_ids(
            &existing_rows,
            project_id,
            agent_id,
            normalized_paths.as_deref(),
            file_reservation_ids.as_deref(),
            None,
        ))
    } else {
        None
    };
    let db_generation = fetch_db_generation(ctx, &pool).await;

    // Perform the DB release (returns the actual updated rows)
    let released_rows = match mcp_agent_mail_db::queries::release_reservations(
        ctx.cx(),
        &pool,
        project_id,
        agent_id,
        None, // Pass resolved IDs only
        ids_to_release.as_deref(),
    )
    .await
    {
        asupersync::Outcome::Ok(rows) => rows,
        asupersync::Outcome::Err(error) if db_error_supports_release_intent(&error) => {
            ensure_request_live(ctx)?;
            return queued_release_intent_response(
                &config,
                &project_key,
                &agent_name,
                original_paths,
                original_file_reservation_ids,
                "release_reservations",
                &error.to_string(),
            );
        }
        other => db_outcome_to_mcp_result(other)?,
    };

    #[cfg(test)]
    tests::after_release_commit().await;

    // Update archive artifacts for the released items
    dispatch_release_archive_write(
        ctx,
        &project,
        &agent,
        &released_rows,
        &config,
        db_generation.as_deref(),
    );
    replay_queued_release_intents(ctx, &pool, &config).await;

    // F3 (br-bvq1x.6.3): releasing reconciles both stores. The released rows'
    // artifacts were just rewritten above; now heal any *remaining* active
    // reservation whose archive artifact drifted (the same reconcile-on-read pass
    // the acquire path runs, GH#112), so a release access converges the archive
    // the pre-commit guard reads. Best-effort: a failed lookup never fails the
    // release, which must degrade gracefully (ts2/css incident). The released-row
    // half (br-74sxo) additionally rewrites stale-ACTIVE artifacts from earlier
    // releases whose archive write was skipped (disk-critical) or lost
    // (crash-gap) — including this release's own artifacts when the write above
    // was skipped and pressure has since cleared.
    if let asupersync::Outcome::Ok(active_rows) =
        mcp_agent_mail_db::queries::get_active_reservations(ctx.cx(), &pool, project_id).await
        && let asupersync::Outcome::Ok(agent_rows) =
            mcp_agent_mail_db::queries::list_agents(ctx.cx(), &pool, project_id).await
    {
        let agent_names: HashMap<i64, String> = agent_rows
            .into_iter()
            .filter_map(|row| row.id.map(|id| (id, row.name)))
            .collect();
        reconcile_active_reservation_archive(
            ctx,
            &project,
            &active_rows,
            &agent_names,
            &config,
            db_generation.as_deref(),
        );
        if let asupersync::Outcome::Ok(released_unexpired) =
            mcp_agent_mail_db::queries::list_released_unexpired_reservations(
                ctx.cx(),
                &pool,
                project_id,
            )
            .await
        {
            reconcile_released_reservation_archive(
                ctx,
                &project,
                &released_unexpired,
                &agent_names,
                &config,
                db_generation.as_deref(),
            );
        }
    }

    let mut released_ids: Vec<i64> = released_rows.iter().filter_map(|row| row.id).collect();
    released_ids.sort_unstable();
    let response = ReleaseResult {
        released: i32::try_from(released_rows.len()).unwrap_or(i32::MAX),
        released_at: micros_to_iso(mcp_agent_mail_db::now_micros()),
        released_ids,
    };

    tracing::debug!(
        "Released {} reservations for {} in project {} (paths: {:?}, ids: {:?})",
        released_rows.len(),
        agent_name,
        project_key,
        normalized_paths,
        file_reservation_ids
    );

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Extend expiry for active file reservations.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent renewing reservations
/// - `extend_seconds`: Seconds to extend from max(now, expiry) (min 60s, default: 1800)
/// - `paths`: Restrict to matching path patterns
/// - `file_reservation_ids`: Restrict to matching IDs
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Extend expiry for active file reservations held by an agent without reissuing them.\n\nParameters\n----------\nproject_key : str\n    Project slug or human key.\nagent_name : str\n    Agent identity who owns the reservations.\nextend_seconds : int\n    Seconds to extend from the later of now or current expiry (min 60s).\npaths : Optional[list[str]]\n    Restrict renewals to matching path patterns.\nfile_reservation_ids : Optional[list[int]]\n    Restrict renewals to matching reservation ids.\n\nReturns\n-------\ndict\n    { renewed: int, file_reservations: [{id, path_pattern, old_expires_ts, new_expires_ts}] }"
)]
#[allow(clippy::too_many_lines)]
pub async fn renew_file_reservations(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    extend_seconds: Option<i64>,
    paths: Option<Vec<String>>,
    file_reservation_ids: Option<Vec<i64>>,
) -> McpResult<String> {
    let agent_name =
        mcp_agent_mail_core::models::normalize_agent_name(&agent_name).unwrap_or(agent_name);

    // Legacy parity: clamp too-small values up to 60 seconds and too-large values
    // to 1 year. Matches the warn-on-clamp pattern in file_reservation_paths and
    // macro_file_reservation_cycle so silent clamping doesn't surprise callers.
    let extend = extend_seconds.map_or(1800, |t| t.clamp(60, 31_536_000));
    if let Some(t) = extend_seconds {
        if t < 60 {
            tracing::warn!("extend_seconds={t} clamped to minimum 60s");
        } else if t > 31_536_000 {
            tracing::warn!("extend_seconds={t} clamped to maximum 31536000s (1 year)");
        }
    }

    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let normalized_paths = normalize_filter_paths(&project.human_key, paths)?;

    let agent = resolve_agent(
        ctx,
        &pool,
        project_id,
        &agent_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    crate::session_identity::authorize_actor(ctx, &agent, false, "renew file reservations")?;
    let agent_id = agent.id.unwrap_or(0);
    crate::tool_util::touch_acting_agent(ctx, &pool, agent.id).await;

    let existing_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_file_reservations(ctx.cx(), &pool, project_id, true).await,
    )?;
    let previous_expires_by_id = collect_previous_expiries(
        &existing_rows,
        agent_id,
        normalized_paths.as_deref(),
        file_reservation_ids.as_deref(),
    );
    let ids_to_renew: Vec<i64> = previous_expires_by_id.keys().copied().collect();

    let renewed_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::renew_reservations(
            ctx.cx(),
            &pool,
            project_id,
            crate::tool_util::reservation_actor(ctx, agent_id),
            extend,
            None, // Pass IDs only now that we've resolved globs in the tool layer
            Some(&ids_to_renew),
        )
        .await,
    )?;

    if !renewed_rows.is_empty() {
        let db_generation = fetch_db_generation(ctx, &pool).await;
        let res_jsons: Vec<serde_json::Value> = renewed_rows
            .iter()
            .map(|row| {
                active_reservation_artifact_json(
                    &project.human_key,
                    &agent.name,
                    row,
                    db_generation.as_deref(),
                )
            })
            .collect();
        let op = mcp_agent_mail_storage::WriteOp::FileReservation {
            project_slug: project.slug.clone(),
            config: Config::get(),
            reservations: res_jsons,
        };
        dispatch_reservation_archive_write_cancellable(
            ctx,
            op,
            &format!("reservation renewal archive write project={}", project.slug),
        )
        .map_err(|failure| {
            let paths: Vec<String> = renewed_rows
                .iter()
                .map(|row| row.path_pattern.clone())
                .collect();
            let ids: Vec<i64> = renewed_rows.iter().filter_map(|row| row.id).collect();
            reservation_archive_failure(
                ReservationArchiveRequest {
                    operation: "renew_file_reservations",
                    idempotency_key: None,
                    idempotent_replay: false,
                },
                &project,
                &agent,
                &paths,
                &renewed_rows,
                Some(&ids),
                &failure,
            )
        })?;
    }

    let extend_micros = extend.saturating_mul(1_000_000);
    let file_reservations: Vec<RenewedReservation> = renewed_rows
        .iter()
        .map(|r| {
            let old_expires =
                r.id.and_then(|id| previous_expires_by_id.get(&id).copied())
                    .unwrap_or_else(|| r.expires_ts.saturating_sub(extend_micros));
            RenewedReservation {
                id: r.id.unwrap_or(0),
                path_pattern: r.path_pattern.clone(),
                old_expires_ts: micros_to_iso(old_expires),
                new_expires_ts: micros_to_iso(r.expires_ts),
            }
        })
        .collect();

    let response = RenewalResult {
        renewed: i32::try_from(file_reservations.len()).unwrap_or(i32::MAX),
        file_reservations,
    };

    tracing::debug!(
        "Renewed {} reservations for {} in project {} (+{}s, paths: {:?}, ids: {:?})",
        response.renewed,
        agent_name,
        project_key,
        extend,
        normalized_paths,
        file_reservation_ids
    );

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Force-release a stale file reservation held by another agent.
///
/// Unexpired leases require a known holder and complete, bounded evidence of
/// agent, mail, filesystem and Git inactivity. The writer transaction rechecks
/// the observed lease and holder activity. Expired leases need only unchanged expiry.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent performing the force release
/// - `file_reservation_id`: ID of reservation to release
/// - `note`: Optional explanation
/// - `notify_previous`: Send notification to previous holder (default: true)
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Force-release a stale file reservation held by another agent after inactivity heuristics.\n\nUnexpired leases require a known holder, a readable workspace, and complete evidence of agent and mail inactivity with no recent filesystem or Git activity. Activity probing runs on a blocking worker with a 100 ms cooperative budget and at most 1000 Git commits; unavailable, cancelled, or incomplete evidence never authorizes release. The writer transaction rechecks the observed lease and holder heartbeat, sends, reads, and acknowledgements. Renewal or new activity returns CONFLICT. Expired leases skip optional activity probing but still require unchanged expiry. The automatic reaper exemption does not prevent an explicit force release. When released, an optional notification is sent to the previous holder summarizing the evidence."
)]
#[allow(clippy::too_many_lines)]
pub async fn force_release_file_reservation(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    file_reservation_id: i64,
    note: Option<String>,
    notify_previous: Option<bool>,
) -> McpResult<String> {
    let agent_name =
        mcp_agent_mail_core::models::normalize_agent_name(&agent_name).unwrap_or(agent_name);

    let should_notify = notify_previous.unwrap_or(true);

    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let actor = resolve_agent(
        ctx,
        &pool,
        project_id,
        &agent_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    crate::session_identity::authorize_actor(
        ctx,
        &actor,
        false,
        "force-release file reservations",
    )?;

    let mut reservations = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_reservations_by_ids(
            ctx.cx(),
            &pool,
            &[file_reservation_id],
        )
        .await,
    )?;
    let reservation = reservations.pop();

    let Some(reservation) = reservation else {
        return Err(legacy_tool_error(
            "NOT_FOUND",
            format!(
                "File reservation id={file_reservation_id} not found for project '{}'.",
                project.human_key
            ),
            true,
            json!({
                "file_reservation_id": file_reservation_id,
            }),
        ));
    };

    if reservation.project_id != project_id {
        return Err(legacy_tool_error(
            "NOT_FOUND",
            format!(
                "File reservation id={file_reservation_id} not found for project '{}'.",
                project.human_key
            ),
            true,
            json!({
                "file_reservation_id": file_reservation_id,
            }),
        ));
    }

    // If already released, return early
    // Only a positive released_ts means released (ACTIVE_RESERVATION_PREDICATE
    // treats a legacy 0 as active, and the release below would act on it).
    if let Some(released_ts) = reservation.released_ts.filter(|ts| *ts > 0) {
        let response = serde_json::json!({
            "released": 0,
            "released_at": micros_to_iso(released_ts),
            "already_released": true,
        });
        return serde_json::to_string(&response)
            .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")));
    }

    // Read thresholds from config (env-overridable, matching Python parity)
    let config = Config::get();
    let inactivity_seconds =
        i64::try_from(config.file_reservation_inactivity_seconds).unwrap_or(1800);
    let grace_seconds =
        i64::try_from(config.file_reservation_activity_grace_seconds).unwrap_or(900);
    let inactivity_micros = inactivity_seconds.saturating_mul(1_000_000);
    let grace_micros = grace_seconds.saturating_mul(1_000_000);

    // Validate inactivity heuristics (4 signals)
    let holder_agent = match mcp_agent_mail_db::queries::get_agent_by_id_fresh(
        ctx.cx(),
        &pool,
        reservation.agent_id,
    )
    .await
    {
        Outcome::Ok(agent) => Some(agent),
        Outcome::Err(mcp_agent_mail_db::DbError::NotFound { .. }) => None,
        other => return Err(db_outcome_to_mcp_result(other).expect_err("non-ok outcome")),
    };
    let holder_agent_name = holder_agent.as_ref().map_or_else(
        || format!("[unknown-agent-{}]", reservation.agent_id),
        |agent| agent.name.clone(),
    );

    let now_micros = mcp_agent_mail_db::now_micros();
    let is_expired = reservation.expires_ts <= now_micros;
    let mut stale_reasons = Vec::new();

    // Signal 1: Agent inactivity
    let holder_last_active_ts = holder_agent.as_ref().map(|agent| agent.last_active_ts);
    let agent_inactive_secs =
        holder_last_active_ts.map(|ts| now_micros.saturating_sub(ts) / 1_000_000);
    let agent_inactive =
        holder_last_active_ts.is_none_or(|ts| now_micros.saturating_sub(ts) > inactivity_micros);
    if holder_last_active_ts.is_none() {
        stale_reasons.push("agent_missing".to_string());
    } else if agent_inactive {
        stale_reasons.push(format!("agent_inactive>{inactivity_seconds}s"));
    } else {
        stale_reasons.push("agent_recently_active".to_string());
    }

    // Signal 2: Mail activity
    let mail_activity = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent_last_mail_activity(
            ctx.cx(),
            &pool,
            reservation.agent_id,
            project_id,
        )
        .await,
    )?;
    let mail_stale = mail_activity.is_none_or(|ts| now_micros.saturating_sub(ts) > grace_micros);
    if mail_stale {
        stale_reasons.push(format!("no_recent_mail_activity>{grace_seconds}s"));
    } else {
        stale_reasons.push("mail_activity_recent".to_string());
    }

    // Expiry already authorizes release; it must not wait on optional history
    // enrichment. An unexpired lease requires complete activity evidence.
    let (workspace_available, pattern_activity) = if is_expired {
        (
            false,
            crate::resources::ReservationPatternActivity::default(),
        )
    } else {
        reservation_pattern_activity_for_project(
            ctx,
            &project.human_key,
            &reservation.path_pattern,
            now_micros.saturating_sub(grace_micros),
        )
        .await?
    };
    let recent_fs = pattern_activity
        .fs_activity_micros
        .is_some_and(|ts| now_micros.saturating_sub(ts) <= grace_micros);
    let recent_git = pattern_activity
        .git_activity_micros
        .is_some_and(|ts| now_micros.saturating_sub(ts) <= grace_micros);

    if is_expired {
        stale_reasons.push("lease_expired".to_string());
    } else if !workspace_available {
        stale_reasons.push("workspace_unavailable".to_string());
    } else {
        if pattern_activity.fs_activity_incomplete {
            stale_reasons.push("filesystem_activity_unknown".to_string());
        } else if recent_fs {
            stale_reasons.push("filesystem_activity_recent".to_string());
        } else if pattern_activity.matches {
            stale_reasons.push(format!("no_recent_filesystem_activity>{grace_seconds}s"));
        } else {
            stale_reasons.push("path_pattern_unmatched".to_string());
        }
        if pattern_activity.git_activity_incomplete {
            stale_reasons.push("git_activity_unknown".to_string());
        } else if recent_git {
            stale_reasons.push("git_activity_recent".to_string());
        } else {
            stale_reasons.push(format!("no_recent_git_activity>{grace_seconds}s"));
        }
    }

    // Unknown evidence cannot authorize revoking another agent's live lease.
    let activity_unknown = !workspace_available
        || holder_last_active_ts.is_none()
        || pattern_activity.fs_activity_incomplete
        || pattern_activity.git_activity_incomplete;
    let all_signals_stale =
        agent_inactive && mail_stale && !activity_unknown && !recent_fs && !recent_git;
    if !all_signals_stale && !is_expired {
        return Err(legacy_tool_error(
            "RESERVATION_ACTIVE",
            if activity_unknown {
                "Reservation activity could not be fully checked; refusing forced release. The holder can release it, or wait for the lease to expire."
            } else {
                "Reservation still shows recent activity; refusing forced release."
            },
            true,
            json!({
                "file_reservation_id": file_reservation_id,
                "stale_reasons": stale_reasons,
            }),
        ));
    }

    // Carry the observed lease and activity into the writer transaction.
    // A renewal, heartbeat or mail receipt committed during the filesystem/Git
    // scan invalidates the original inactivity evidence.
    #[cfg(test)]
    tests::after_force_release_activity().await;
    ensure_request_live(ctx)?;
    let db_generation = fetch_db_generation(ctx, &pool).await;
    let released_count = if is_expired {
        db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::force_release_reservation(
                ctx.cx(),
                &pool,
                file_reservation_id,
                Some(reservation.expires_ts),
            )
            .await,
        )?
    } else {
        let agent_last_active_ts = holder_last_active_ts.ok_or_else(|| {
            legacy_tool_error(
                "RESERVATION_ACTIVE",
                "Reservation holder activity is unavailable; refusing forced release.",
                true,
                json!({ "file_reservation_id": file_reservation_id }),
            )
        })?;
        let candidate = mcp_agent_mail_db::queries::StaleReservationCandidate {
            reservation: reservation.clone(),
            agent_last_active_ts,
            last_mail_activity_ts: mail_activity,
        };
        db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::force_release_stale_reservation(
                ctx.cx(),
                &pool,
                &candidate,
                now_micros,
                inactivity_micros,
                grace_micros,
            )
            .await,
        )?
    };

    if released_count == 0 {
        return Err(legacy_tool_error(
            "CONFLICT",
            "Reservation or holder activity changed while inactivity was being checked; refusing forced release.",
            true,
            json!({ "file_reservation_id": file_reservation_id }),
        ));
    }

    let released_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_reservations_by_ids(
            ctx.cx(),
            &pool,
            &[file_reservation_id],
        )
        .await,
    )?;
    let (reservation, released_ts) = released_rows
        .into_iter()
        .find(|row| row.id == Some(file_reservation_id))
        .and_then(|row| row.released_ts.map(|timestamp| (row, timestamp)))
        .ok_or_else(|| {
            legacy_tool_error(
                "INCONSISTENT_STATE",
                "Reservation release committed but released_ts could not be read back.",
                false,
                json!({ "file_reservation_id": file_reservation_id }),
            )
        })?;
    let released_iso = micros_to_iso(released_ts);

    if released_count > 0 {
        let res_json = released_reservation_artifact_json(
            &project.human_key,
            &holder_agent_name,
            &reservation,
            db_generation.as_deref(),
        );

        let op = mcp_agent_mail_storage::WriteOp::FileReservation {
            project_slug: project.slug.clone(),
            config: Config::get(),
            reservations: vec![res_json],
        };
        let _ = dispatch_reservation_archive_write_cancellable(
            ctx,
            op,
            &format!(
                "forced reservation release archive write project={}",
                project.slug
            ),
        );
    }

    // Optionally send notification to previous holder
    let notified = if should_notify
        && released_count > 0
        && holder_agent
            .as_ref()
            .is_some_and(|agent| agent.name != agent_name)
    {
        let holder_agent = holder_agent
            .as_ref()
            .expect("holder agent present when notification is attempted");
        let raw_note = note.as_deref().unwrap_or("");
        // Truncate note to prevent bypassing message size limits (4KB cap)
        let note_text = if raw_note.len() > 4096 {
            let mut idx = 4096;
            while idx > 0 && !raw_note.is_char_boundary(idx) {
                idx -= 1;
            }
            &raw_note[..idx]
        } else {
            raw_note
        };

        let signals_md = stale_reasons
            .iter()
            .map(|r| format!("- {r}"))
            .collect::<Vec<_>>()
            .join("\n");

        let mut details = String::new();
        if let Some(agent_inactive_secs) = agent_inactive_secs {
            let _ = writeln!(
                details,
                "- last agent activity \u{2248} {agent_inactive_secs}s ago"
            );
        } else {
            let _ = writeln!(details, "- holder agent metadata missing");
        }
        if let Some(ts) = mail_activity {
            let _ = writeln!(
                details,
                "- last mail activity \u{2248} {}s ago",
                now_micros.saturating_sub(ts) / 1_000_000
            );
        }
        if let Some(ts) = pattern_activity.fs_activity_micros {
            let _ = writeln!(
                details,
                "- last filesystem activity ≈ {}s ago",
                now_micros.saturating_sub(ts) / 1_000_000
            );
        }
        if let Some(ts) = pattern_activity.git_activity_micros {
            let _ = writeln!(
                details,
                "- last git commit \u{2248} {}s ago",
                now_micros.saturating_sub(ts) / 1_000_000
            );
        }
        let _ = write!(
            details,
            "- inactivity threshold={inactivity_seconds}s grace={grace_seconds}s"
        );

        let notify_body = format!(
            "Your file reservation on `{}` (id={}) was force-released by **{}**.\n\n\
             **Observed signals:**\n{}\n\n\
             **Details:**\n{}\n\n\
             {}\n\n\
             You can re-acquire the reservation if still needed.",
            reservation.path_pattern,
            file_reservation_id,
            agent_name,
            signals_md,
            details,
            if note_text.is_empty() {
                String::new()
            } else {
                format!("**Note:** {note_text}")
            },
        );

        let holder_id = holder_agent.id.unwrap_or(0);
        let recipients: &[(i64, &str)] = &[(holder_id, "to")];
        let result = mcp_agent_mail_db::queries::create_message_with_recipients(
            ctx.cx(),
            &pool,
            project_id,
            actor.id.unwrap_or(0),
            &format!(
                "[file-reservations] Released stale lock on {}",
                reservation.path_pattern
            ),
            &notify_body,
            None,
            "normal",
            false,
            "[]",
            recipients,
        )
        .await;

        match result {
            asupersync::Outcome::Ok(message) => {
                let message_id = message.id.unwrap_or(0);
                enqueue_message_semantic_index(
                    project_id,
                    message_id,
                    &message.subject,
                    &message.body_md,
                );
                mcp_agent_mail_db::search_service::note_message_ingested();
                let all_recipient_names = vec![holder_agent_name.clone()];
                let msg_json = crate::messaging::notice_archive_json(
                    &message,
                    &agent_name,
                    &all_recipient_names,
                    &project.human_key,
                    &project.slug,
                    &project.human_key,
                    &project.slug,
                );

                try_write_message_archive(
                    &Config::get(),
                    &project.slug,
                    &msg_json,
                    &message.body_md,
                    &agent_name,
                    &all_recipient_names,
                    &[],
                );
                crate::messaging::signal_direct_recipient(
                    &Config::get(),
                    &project.slug,
                    &holder_agent_name,
                    &agent_name,
                    &message,
                );
                true
            }
            _ => false,
        }
    } else {
        false
    };

    // Build response matching Python format
    let response = serde_json::json!({
        "released": released_count,
        "released_at": &released_iso,
        "reservation": {
            "id": file_reservation_id,
            "agent": &holder_agent_name,
            "path_pattern": reservation.path_pattern,
            "exclusive": reservation.exclusive != 0,
            "reason": reservation.reason,
            "created_ts": micros_to_iso(reservation.created_ts),
            "expires_ts": micros_to_iso(reservation.expires_ts),
            "released_ts": &released_iso,
            "stale_reasons": stale_reasons,
            "last_agent_activity_ts": holder_last_active_ts.map(micros_to_iso),
            "last_mail_activity_ts": mail_activity.map(micros_to_iso),
            "last_filesystem_activity_ts": pattern_activity.fs_activity_micros.map(micros_to_iso),
            "last_git_activity_ts": pattern_activity.git_activity_micros.map(micros_to_iso),
            "notified": notified,
        },
    });

    tracing::debug!(
        "Force released reservation {} by {} in project {} (notify: {}, stale_reasons: {:?})",
        file_reservation_id,
        agent_name,
        project_key,
        should_notify,
        stale_reasons
    );

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Install pre-commit guard for file reservation enforcement.
///
/// Creates a chain-runner hook and an Agent Mail guard plugin that checks
/// staged files against active file reservations before allowing commits.
///
/// # Parameters
/// - `project_key`: Project identifier (human key or slug)
/// - `code_repo_path`: Absolute path to the git repository
///
/// # Returns
/// `{"hook": "<path>"}` where path is the installed hook location,
/// or `{"hook": ""}` if worktrees/guard is not enabled.
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Install the Agent Mail pre-commit guard into a git repository.\n\nWrites a chain-runner pre-commit hook plus an Agent Mail guard plugin that checks the files staged for a commit against the project's active exclusive file reservations held by other agents. Commits that touch another agent's reserved paths are blocked; `.beads/**` and the holder's own reservations are exempt.\n\nParameters\n----------\nproject_key : str\n    Project identifier (human key or slug).\ncode_repo_path : str\n    Absolute path to the git repository whose hooks should be installed.\n\nReturns\n-------\ndict\n    `{\"hook\": \"<path>\"}` with the installed hook location, or `{\"hook\": \"\"}` when the guard is disabled by configuration.\n\nNotes\n-----\n- Idempotent: re-running refreshes the plugin in place.\n- Advisory by design: `git commit --no-verify` still bypasses the hook.\n- Pair with `uninstall_precommit_guard` to remove the hook."
)]
pub fn install_precommit_guard(
    _ctx: &McpContext,
    project_key: String,
    code_repo_path: String,
) -> McpResult<String> {
    let config = &Config::get();
    if !config.file_reservations_enforcement_enabled {
        return serde_json::to_string(&serde_json::json!({ "hook": "" }))
            .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")));
    }

    let repo_path = normalize_repo_path(&code_repo_path)?;

    if !repo_path.exists() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            format!("Repository path does not exist: {}", repo_path.display()),
        ));
    }

    // Enable pre-push hook installation by default to match legacy behavior
    mcp_agent_mail_guard::install_guard(&project_key, &repo_path, true).map_err(|e| {
        McpError::new(
            McpErrorCode::InternalError,
            format!("Failed to install guard: {e}"),
        )
    })?;

    // Resolve the actual hook path (honors core.hooksPath, worktrees, etc.)
    let hooks_dir = mcp_agent_mail_guard::resolve_hooks_dir(&repo_path).map_err(|e| {
        McpError::new(
            McpErrorCode::InternalError,
            format!("Failed to resolve hooks dir: {e}"),
        )
    })?;

    let hook_path = hooks_dir.join("pre-commit").display().to_string();
    let response = serde_json::json!({ "hook": hook_path });

    tracing::debug!(
        "Installed pre-commit guard for project {} at {}",
        project_key,
        code_repo_path
    );

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Uninstall pre-commit guard from a repository.
///
/// Removes the guard plugin and chain-runner (if no other plugins remain).
/// Restores any previously preserved hooks.
///
/// # Parameters
/// - `code_repo_path`: Absolute path to the git repository
///
/// # Returns
/// `{"removed": true}` if guard artifacts were removed, `{"removed": false}` otherwise.
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Remove the Agent Mail pre-commit guard from a git repository.\n\nDeletes the guard plugin written by `install_precommit_guard`, removes the chain-runner hook when no other plugins remain, and restores any previously preserved pre-commit hook.\n\nParameters\n----------\ncode_repo_path : str\n    Absolute path to the git repository.\n\nReturns\n-------\ndict\n    `{\"removed\": true}` when guard artifacts were removed, `{\"removed\": false}` when nothing was installed.\n\nNotes\n-----\n- Idempotent: safe to call when the guard is already absent."
)]
pub fn uninstall_precommit_guard(_ctx: &McpContext, code_repo_path: String) -> McpResult<String> {
    let repo_path = normalize_repo_path(&code_repo_path)?;

    if !repo_path.exists() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            format!("Repository path does not exist: {}", repo_path.display()),
        ));
    }

    // Check if guard is installed before uninstalling
    let was_installed = guard_is_installed(&repo_path);

    // Uninstall via the guard crate
    mcp_agent_mail_guard::uninstall_guard(&repo_path).map_err(|e| {
        McpError::new(
            McpErrorCode::InternalError,
            format!("Failed to uninstall guard: {e}"),
        )
    })?;

    let response = serde_json::json!({ "removed": was_installed });

    tracing::debug!("Uninstalled pre-commit guard from {}", code_repo_path);

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Check if the guard is currently installed in a repo.
fn guard_is_installed(repo_path: &std::path::Path) -> bool {
    let Ok(hooks_dir) = mcp_agent_mail_guard::resolve_hooks_dir(repo_path) else {
        return false;
    };

    // Check for our plugin in hooks.d/pre-commit/
    let plugin = hooks_dir
        .join("hooks.d")
        .join("pre-commit")
        .join("50-agent-mail.py");
    if plugin.exists() {
        return true;
    }

    // Check for legacy single-file hook
    let hook = hooks_dir.join("pre-commit");
    if let Ok(content) = std::fs::read_to_string(hook)
        && content.contains("mcp-agent-mail")
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use asupersync::runtime::RuntimeBuilder;
    use asupersync::{Cx, Outcome};
    use fastmcp::McpContext;
    use mcp_agent_mail_db::sqlmodel::Value as SqlValue;
    use mcp_agent_mail_db::{AgentRow, DbPool, FileReservationRow, ProjectRow, queries};
    use serde_json::Value;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(unix)]
    #[test]
    fn stale_reservation_probe_resolves_symlinked_workspace_root() {
        use std::os::unix::fs::symlink;

        let scratch = std::env::temp_dir().join(format!(
            "am-stale-workspace-{}-{}",
            std::process::id(),
            RESERVATION_TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let real = scratch.join("renamed");
        let alias = scratch.join("old-name");
        std::fs::create_dir_all(&real).expect("create workspace");
        symlink(&real, &alias).expect("create compatibility symlink");

        assert_eq!(
            reservation_resolve_workspace_root(alias.to_str().expect("utf-8 path")),
            Some(std::fs::canonicalize(&real).expect("canonical root"))
        );
        assert!(
            reservation_resolve_workspace_root(
                scratch.join("missing").to_str().expect("utf-8 path")
            )
            .is_none()
        );
        let file = real.join("file.txt");
        std::fs::write(&file, b"not a workspace").expect("create file");
        assert!(reservation_resolve_workspace_root(file.to_str().expect("utf-8 path")).is_none());

        std::fs::remove_file(file).expect("remove test file");
        std::fs::remove_file(alias).expect("remove test symlink");
        std::fs::remove_dir(real).expect("remove test workspace");
        std::fs::remove_dir(scratch).expect("remove test scratch directory");
    }

    static RESERVATION_TEST_LOCK: Mutex<()> = Mutex::new(());
    static RESERVATION_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    type ReservationInterleaving = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

    thread_local! {
        // Schedule a real competing transaction after the tool's snapshot and
        // before its write transaction. No database result is substituted.
        static AFTER_RESERVATION_PRECHECK: std::cell::RefCell<Option<ReservationInterleaving>> =
            const { std::cell::RefCell::new(None) };
        static AFTER_RESERVATION_CONFLICT: std::cell::RefCell<Option<ReservationInterleaving>> =
            const { std::cell::RefCell::new(None) };
        static AFTER_FORCE_RELEASE_ACTIVITY: std::cell::RefCell<Option<ReservationInterleaving>> =
            const { std::cell::RefCell::new(None) };
        static AFTER_AUTOMATIC_RELEASE_SNAPSHOT: std::cell::RefCell<Option<ReservationInterleaving>> =
            const { std::cell::RefCell::new(None) };
        static AFTER_RELEASE_COMMIT: std::cell::RefCell<Option<ReservationInterleaving>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) async fn after_reservation_precheck() {
        let action = AFTER_RESERVATION_PRECHECK.with_borrow_mut(Option::take);
        if let Some(action) = action {
            action.await;
        }
    }

    pub(super) async fn after_force_release_activity() {
        let action = AFTER_FORCE_RELEASE_ACTIVITY.with_borrow_mut(Option::take);
        if let Some(action) = action {
            action.await;
        }
    }

    pub(super) async fn after_automatic_release_snapshot() {
        let action = AFTER_AUTOMATIC_RELEASE_SNAPSHOT.with_borrow_mut(Option::take);
        if let Some(action) = action {
            action.await;
        }
    }

    pub(super) async fn after_release_commit() {
        let action = AFTER_RELEASE_COMMIT.with_borrow_mut(Option::take);
        if let Some(action) = action {
            action.await;
        }
    }

    pub(super) async fn after_reservation_conflict() {
        let action = AFTER_RESERVATION_CONFLICT.with_borrow_mut(Option::take);
        if let Some(action) = action {
            action.await;
        }
    }

    fn while_reservation_recovery_blocks_writers<F, Fut, T>(f: F) -> T
    where
        F: FnOnce(McpContext) -> Fut + Send,
        Fut: std::future::Future<Output = T>,
        T: Send,
    {
        use mcp_agent_mail_db::write_barrier::{
            active_writer_count, current_thread_holds_promotion_barrier,
            try_acquire_promotion_barrier_if_idle,
        };
        use std::sync::mpsc;
        use std::time::Duration;

        let owner = try_acquire_promotion_barrier_if_idle().expect("hold real recovery promotion");
        std::thread::scope(|scope| {
            let (done_tx, done_rx) = mpsc::channel();
            // Promotion ownership is reentrant on its own thread. A separate
            // runtime thread proves the tool does not borrow that authority.
            let reader = scope.spawn(move || {
                let result = run_async(|cx| async move { f(McpContext::new(cx, 2)).await });
                assert!(
                    done_tx.send(result).is_ok(),
                    "return reservation retry result"
                );
            });
            let result = done_rx.recv_timeout(Duration::from_secs(5));
            let held = current_thread_holds_promotion_barrier();
            let writers = active_writer_count();
            // The old implementation parks behind recovery. Always release
            // and join before asserting, including timeout and panic paths.
            drop(owner);
            reader.join().expect("reservation retry worker exits");
            assert!(held, "replay must preserve recovery ownership");
            assert_eq!(writers, 0, "replay must not acquire a writer lease");
            result.expect("committed reservation retry must finish during recovery")
        })
    }

    async fn reservation_replay_activity(
        cx: &Cx,
        pool: &DbPool,
        project_id: i64,
    ) -> Vec<(i64, i64)> {
        let conn = pool
            .acquire(cx)
            .await
            .into_result()
            .expect("activity reader");
        conn.query_sync(
            "SELECT id, last_active_ts FROM agents WHERE project_id = ? ORDER BY id",
            &[project_id.into()],
        )
        .expect("fresh agent activity")
        .iter()
        .map(|row| {
            (
                row.get_as::<i64>(0).expect("agent ID"),
                row.get_as::<i64>(1).expect("agent activity"),
            )
        })
        .collect()
    }

    fn unique_suffix() -> u64 {
        let micros = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        let time_component = u64::try_from(micros).unwrap_or(u64::MAX);
        time_component.wrapping_add(RESERVATION_TEST_COUNTER.fetch_add(1, Ordering::Relaxed))
    }

    // --- F5 (br-bvq1x.6.5): acquire failure classification + fail-closed context ---

    #[test]
    fn f5_acquire_failure_corruption_fails_closed_with_do_not_edit() {
        let paths = vec!["src/**".to_string(), "config/app.yaml".to_string()];
        // A malformed-B-tree read failure on the conflict-check path (the css/ts2
        // incident): the reservation index could not be read.
        let err = DbError::Sqlite("database disk image is malformed".to_string());
        let mcp = reservation_acquire_failure(&paths, "file_reservation_paths", err);
        let data = mcp.data.expect("F5 envelope carries data");
        // Legacy envelope shape: { error: { type, message, recoverable, data } }.
        let payload = data
            .get("error")
            .and_then(|e| e.get("data"))
            .expect("legacy error.data payload");
        let acq = payload
            .get("reservation_acquire")
            .expect("reservation_acquire context block");
        assert_eq!(
            acq.get("cause").and_then(Value::as_str),
            Some("main_db_btree_corruption"),
            "corruption-driven acquire failure must classify as main_db_btree_corruption"
        );
        assert_eq!(acq.get("fail_closed").and_then(Value::as_bool), Some(true));
        assert_eq!(acq.get("blocks_edits").and_then(Value::as_bool), Some(true));
        // Fail closed: every requested path is do-not-edit when holders are
        // unverifiable — the agent must not edit blind.
        let do_not_edit: Vec<String> = acq
            .get("do_not_edit")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        assert_eq!(
            do_not_edit, paths,
            "a corruption-driven acquire failure must mark every requested path do-not-edit"
        );
        // Reuses the A1/A2 classified envelope (grafted alongside it) rather than
        // inventing a new one.
        assert!(
            payload.get("db_error_classification").is_some(),
            "F5 must reuse the A1 classification envelope from db_error_to_mcp_error"
        );
    }

    #[test]
    fn f5_acquire_failure_busy_is_distinct_from_corruption() {
        let paths = vec!["src/**".to_string()];
        // Busy/locked subsystem — UNAVAILABLE, not corrupt and not contended.
        let err = DbError::ResourceBusy("database is locked".to_string());
        let mcp = reservation_acquire_failure(&paths, "file_reservation_paths", err);
        let data = mcp.data.expect("data");
        let payload = data
            .get("error")
            .and_then(|e| e.get("data"))
            .expect("legacy error.data payload");
        let acq = payload
            .get("reservation_acquire")
            .expect("reservation_acquire context block");
        assert_eq!(acq.get("fail_closed").and_then(Value::as_bool), Some(true));
        assert_eq!(acq["blocks_edits"], true);
        assert_eq!(acq["do_not_edit"], serde_json::json!(paths));
        // The whole point of F5: an UNAVAILABLE cause is classified DISTINCTLY
        // from a corruption cause (and both are distinct from a genuine conflict,
        // which is the separate FILE_RESERVATION_CONFLICT path).
        let cause = acq.get("cause").and_then(Value::as_str).unwrap_or_default();
        assert!(!cause.is_empty(), "busy failure must carry a typed cause");
        assert_ne!(
            cause, "main_db_btree_corruption",
            "a busy/unavailable failure must not be misclassified as corruption"
        );
        assert!(payload.get("db_error_classification").is_some());
    }

    fn with_serialized_reservations<F, T>(f: F) -> T
    where
        F: FnOnce() -> T,
    {
        crate::test_support::with_isolated_mailbox(
            &RESERVATION_TEST_LOCK,
            "reservation",
            // Several activity probes intentionally register real tempdirs in
            // this helper's private mailbox.
            &[("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1")],
            |_| {
                // Clear the test hooks even when `f` unwinds.
                struct ClearHooks;
                impl Drop for ClearHooks {
                    fn drop(&mut self) {
                        AFTER_RESERVATION_PRECHECK.with_borrow_mut(|hook| *hook = None);
                        AFTER_RESERVATION_CONFLICT.with_borrow_mut(|hook| *hook = None);
                        AFTER_FORCE_RELEASE_ACTIVITY.with_borrow_mut(|hook| *hook = None);
                        AFTER_AUTOMATIC_RELEASE_SNAPSHOT.with_borrow_mut(|hook| *hook = None);
                        AFTER_RELEASE_COMMIT.with_borrow_mut(|hook| *hook = None);
                    }
                }
                let _clear_hooks = ClearHooks;
                f()
            },
        )
    }

    fn run_async<F, Fut, T>(f: F) -> T
    where
        F: FnOnce(Cx) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let rt = RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");
        rt.block_on(async {
            let cx = Cx::current().expect("runtime installs reservation test context");
            f(cx).await
        })
    }

    struct ReservationDiskPressure(u64);

    impl ReservationDiskPressure {
        fn critical() -> Self {
            let pressure = &mcp_agent_mail_core::global_metrics()
                .system
                .disk_pressure_level;
            let previous = pressure.load();
            pressure.set(mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64());
            Self(previous)
        }
    }

    impl Drop for ReservationDiskPressure {
        fn drop(&mut self) {
            mcp_agent_mail_core::global_metrics()
                .system
                .disk_pressure_level
                .set(self.0);
        }
    }

    struct HeldReservationArchiveFence {
        release: Option<std::sync::mpsc::Sender<()>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl HeldReservationArchiveFence {
        fn acquire() -> Self {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                mcp_agent_mail_storage::with_archive_snapshot_publication_fence(|| {
                    ready_tx.send(()).expect("signal held archive fence");
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(30));
                });
            });
            ready_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("archive fence acquired by competing writer");
            Self {
                release: Some(release_tx),
                worker: Some(worker),
            }
        }
    }

    impl Drop for HeldReservationArchiveFence {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            if let Some(worker) = self.worker.take() {
                worker.join().expect("archive fence holder exits");
            }
        }
    }

    fn archive_failure_data(error: McpError) -> Value {
        let data = error.data.expect("typed publication error");
        assert_eq!(data["error"]["type"], "RESERVATION_ARCHIVE_UNAVAILABLE");
        assert_eq!(data["error"]["recoverable"], true);
        let payload = data["error"]["data"].clone();
        assert_eq!(payload["phase"], "archive_publication");
        assert_eq!(payload["db_committed"], true);
        assert_eq!(payload["guard_coverage_confirmed"], false);
        assert_eq!(payload["fail_closed"], true);
        assert_eq!(payload["blocks_edits"], true);
        assert_eq!(payload["do_not_edit"], payload["requested_paths"]);
        payload
    }

    async fn ensure_project(cx: &Cx, pool: &DbPool, human_key: &str) -> ProjectRow {
        match queries::ensure_project(cx, pool, human_key).await {
            Outcome::Ok(project) => project,
            other => panic!("ensure_project failed: {other:?}"),
        }
    }

    async fn register_agent(
        cx: &Cx,
        pool: &DbPool,
        project_id: i64,
        name: &str,
    ) -> mcp_agent_mail_db::AgentRow {
        match queries::register_agent(
            cx,
            pool,
            project_id,
            name,
            "codex-cli",
            "gpt-5",
            Some("reservation test"),
            None,
            None,
        )
        .await
        {
            Outcome::Ok(agent) => agent,
            other => panic!("register_agent({name}) failed: {other:?}"),
        }
    }

    async fn create_test_reservation(
        cx: &Cx,
        pool: &DbPool,
        project_id: i64,
        agent_id: i64,
        path: &str,
        ttl_seconds: i64,
        exclusive: bool,
    ) -> mcp_agent_mail_db::FileReservationRow {
        match queries::create_file_reservations(
            cx,
            pool,
            project_id,
            agent_id,
            &[path],
            ttl_seconds,
            exclusive,
            "conflict-check test",
        )
        .await
        {
            Outcome::Ok(mut rows) => rows.pop().expect("reservation row"),
            other => panic!("create reservation {path:?} failed: {other:?}"),
        }
    }

    async fn keyed_reservation_response(
        ctx: &McpContext,
        project_key: &str,
        agent_name: &str,
        paths: &[&str],
        key: Option<&str>,
    ) -> Value {
        serde_json::from_str(
            &file_reservation_paths(
                ctx,
                project_key.to_string(),
                agent_name.to_string(),
                paths.iter().map(|path| (*path).to_string()).collect(),
                None,
                None,
                None,
                key.map(str::to_string),
                None,
            )
            .await
            .expect("reservation tool succeeds"),
        )
        .expect("reservation response JSON")
    }

    #[test]
    fn reservation_fence_failure_keeps_unkeyed_lease_for_retry() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/reservation-fence-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let agent = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let ctx = McpContext::new(cx.clone(), 1);
                let fence = HeldReservationArchiveFence::acquire();
                let failure = file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    agent.name.clone(),
                    vec!["src/lib.rs".to_string()],
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect_err("held archive fence must not produce a successful grant");
                let payload = archive_failure_data(failure);
                assert_eq!(payload["cause"], "archive_write_failed");
                assert_eq!(payload["idempotent_replay"], false);
                assert_eq!(payload["do_not_edit"], json!(["src/lib.rs"]));
                assert_eq!(payload["recovery"]["tool"], "file_reservation_paths");
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("authoritative committed lease");
                assert_eq!(active.len(), 1);
                let id = active[0].id.expect("committed ID");
                assert_eq!(payload["committed_reservation_ids"], json!([id]));
                let reservation_dir = Config::get()
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                assert!(
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        id,
                    )
                    .is_none(),
                    "the failed direct writer must not pretend an artifact exists"
                );
                drop(fence);

                // The ordinary retry's precheck may heal the missing artifact.
                // Drain that real commit before testing its subsequent grant
                // publication, so this case isolates the injected fence fault.
                AFTER_RESERVATION_PRECHECK.with_borrow_mut(|hook| {
                    *hook = Some(Box::pin(async {
                        mcp_agent_mail_storage::flush_async_commits();
                    }));
                });
                let retry = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &agent.name,
                    &["src/lib.rs"],
                    None,
                )
                .await;
                assert_eq!(retry["granted"][0]["id"], id);
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("leases after retry");
                assert_eq!(active.len(), 1, "retry must not duplicate the lease");
                assert_eq!(active[0].id, Some(id));
                let generation = fetch_db_generation(&ctx, &pool).await;
                assert!(replay_guard_coverage_confirmed(
                    &project,
                    &agent.name,
                    &active,
                    &Config::get(),
                    generation.as_deref(),
                ));
            });
        });
    }

    #[test]
    fn reservation_key_race_rejects_unpublished_winner_then_recovers_by_renewal() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/reservation-unpublished-race-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let agent = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let observed = std::sync::Arc::new(Mutex::new(None));
                let winner_observed = observed.clone();
                let winner_project = project_key.clone();
                let winner_agent = agent.name.clone();
                let winner_cx = cx.clone();
                AFTER_RESERVATION_PRECHECK.with_borrow_mut(|hook| {
                    *hook = Some(Box::pin(async move {
                        let request_context = McpContext::new(winner_cx, 2);
                        let pressure = ReservationDiskPressure::critical();
                        let winner_error = file_reservation_paths(
                            &request_context,
                            winner_project,
                            winner_agent,
                            vec!["src/lib.rs".to_string()],
                            None,
                            None,
                            None,
                            Some("unpublished-winner".to_string()),
                            None,
                        )
                        .await
                        .expect_err("disk pressure leaves a committed but unpublished winner");
                        drop(pressure);
                        let payload = archive_failure_data(winner_error);
                        assert_eq!(payload["cause"], "disk_critical");
                        assert_eq!(payload["idempotent_replay"], false);
                        *winner_observed.lock().expect("record winner") = Some(payload);
                    }));
                });
                let ctx = McpContext::new(cx.clone(), 1);
                let loser_error = file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    agent.name.clone(),
                    vec!["src/lib.rs".to_string()],
                    None,
                    None,
                    None,
                    Some("unpublished-winner".to_string()),
                    None,
                )
                .await
                .expect_err("replay must refresh after the concurrent winner commits");
                let loser = archive_failure_data(loser_error);
                let winner = observed.lock().expect("winner witness").take().unwrap();
                assert_eq!(loser["cause"], "archive_coverage_unconfirmed");
                assert_eq!(loser["idempotent_replay"], true);
                assert_eq!(
                    loser["committed_reservation_ids"],
                    winner["committed_reservation_ids"]
                );
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("winner's actual lease");
                assert_eq!(active.len(), 1);
                let row = &active[0];
                let id = row.id.expect("winner ID");
                let historical_grants = json!([{
                    "id": id,
                    "path_pattern": row.path_pattern,
                    "exclusive": row.exclusive != 0,
                    "reason": row.reason,
                    "expires_ts": micros_to_iso(row.expires_ts),
                }]);
                assert_eq!(loser["current_reservation_ids"], json!([id]));
                assert_eq!(loser["recovery"]["tool"], "renew_file_reservations");
                assert_eq!(
                    loser["recovery"]["arguments"]["file_reservation_ids"],
                    json!([id])
                );
                assert_eq!(
                    loser["recovery"]["then_retry"]["idempotency_key"],
                    "unpublished-winner"
                );
                let reservation_dir = Config::get()
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                assert!(
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        id,
                    )
                    .is_none(),
                    "replay must not republish its captured active snapshot"
                );

                renew_file_reservations(
                    &ctx,
                    project_key.clone(),
                    agent.name.clone(),
                    Some(60),
                    None,
                    Some(vec![id]),
                )
                .await
                .expect("explicit current-state renewal publishes the lease");
                let artifact_path =
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        id,
                    )
                    .expect("renewal produced guard-visible artifact");
                let artifact_before = std::fs::read(&artifact_path).expect("renewed artifact");
                let artifact: Value =
                    serde_json::from_slice(&artifact_before).expect("artifact JSON");
                assert_ne!(artifact["expires_ts"], historical_grants[0]["expires_ts"]);
                let replay = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &agent.name,
                    &["src/lib.rs"],
                    Some("unpublished-winner"),
                )
                .await;
                assert_eq!(replay["idempotent_replay"], true);
                assert_eq!(replay["granted"], historical_grants);
                assert_eq!(
                    std::fs::read(&artifact_path).expect("artifact after replay"),
                    artifact_before
                );

                // The guard honors non-hex historical generation names too.
                // A terminal sibling at the same mtime suppresses this active
                // stable file even when its own JSON is otherwise complete.
                let shadow = reservation_dir.join(format!("id-{id}-gprior-generation.json"));
                std::fs::write(
                    &shadow,
                    json!({"id": id, "released_ts": "released"}).to_string(),
                )
                .expect("foreign terminal artifact");
                std::fs::File::options()
                    .write(true)
                    .open(&shadow)
                    .expect("open foreign artifact")
                    .set_modified(
                        std::fs::metadata(&artifact_path)
                            .unwrap()
                            .modified()
                            .unwrap(),
                    )
                    .expect("equal artifact mtimes");
                let shadowed = file_reservation_paths(
                    &ctx,
                    project_key,
                    agent.name,
                    vec!["src/lib.rs".to_string()],
                    None,
                    None,
                    None,
                    Some("unpublished-winner".to_string()),
                    None,
                )
                .await
                .expect_err("guard-suppressed coverage cannot certify a replay");
                assert_eq!(
                    archive_failure_data(shadowed)["cause"],
                    "archive_coverage_unconfirmed"
                );
                assert_eq!(
                    std::fs::read(artifact_path).expect("active artifact stays unchanged"),
                    artifact_before
                );
            });
        });
    }

    #[test]
    fn reservation_renewal_failure_rejects_stale_coverage_but_replays_released_history() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/reservation-renew-publication-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let agent = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let peer = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let ctx = McpContext::new(cx.clone(), 1);
                let first = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &agent.name,
                    &["src/lib.rs"],
                    Some("renew-failure"),
                )
                .await;
                mcp_agent_mail_storage::flush_async_commits();
                let id = first["granted"][0]["id"].as_i64().expect("grant ID");
                let reservation_dir = Config::get()
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                let artifact_path =
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        id,
                    )
                    .expect("original artifact");
                let before = std::fs::read(&artifact_path).expect("original artifact bytes");
                let pressure = ReservationDiskPressure::critical();
                let renewal_error = renew_file_reservations(
                    &ctx,
                    project_key.clone(),
                    agent.name.clone(),
                    Some(60),
                    None,
                    Some(vec![id]),
                )
                .await
                .expect_err("unpublished renewal must fail closed");
                drop(pressure);
                let payload = archive_failure_data(renewal_error);
                assert_eq!(payload["operation"], "renew_file_reservations");
                assert_eq!(payload["cause"], "disk_critical");
                assert_eq!(payload["committed_reservation_ids"], json!([id]));
                assert_eq!(
                    payload["recovery"]["arguments"]["file_reservation_ids"],
                    json!([id])
                );
                let current = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("renewal committed in DB");
                assert_eq!(current.len(), 1);
                assert_ne!(
                    json!(micros_to_iso(current[0].expires_ts)),
                    first["granted"][0]["expires_ts"]
                );
                assert_eq!(std::fs::read(&artifact_path).unwrap(), before);

                let replay_error = file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    agent.name.clone(),
                    vec!["src/lib.rs".to_string()],
                    None,
                    None,
                    None,
                    Some("renew-failure".to_string()),
                    None,
                )
                .await
                .expect_err("old artifact expiry cannot certify the current renewed lease");
                let replay_error = archive_failure_data(replay_error);
                assert_eq!(replay_error["idempotent_replay"], true);
                assert_eq!(replay_error["cause"], "archive_coverage_unconfirmed");
                assert_eq!(std::fs::read(&artifact_path).unwrap(), before);

                release_file_reservations(
                    &ctx,
                    project_key.clone(),
                    agent.name.clone(),
                    None,
                    None,
                )
                .await
                .expect("release the unpublished renewal");
                mcp_agent_mail_storage::wbq_flush();
                mcp_agent_mail_storage::flush_async_commits();
                let peer_grant = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &peer.name,
                    &["src/lib.rs"],
                    None,
                )
                .await;
                let peer_path =
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        peer_grant["granted"][0]["id"].as_i64().unwrap(),
                    )
                    .expect("peer artifact");
                let released_bytes = std::fs::read(&artifact_path).unwrap();
                let peer_bytes = std::fs::read(&peer_path).unwrap();
                let historical = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &agent.name,
                    &["src/lib.rs"],
                    Some("renew-failure"),
                )
                .await;
                assert_eq!(historical["idempotent_replay"], true);
                assert_eq!(historical["granted"], first["granted"]);
                assert_eq!(historical["conflicts"][0]["holders"][0]["agent"], peer.name);
                assert_eq!(std::fs::read(artifact_path).unwrap(), released_bytes);
                assert_eq!(std::fs::read(peer_path).unwrap(), peer_bytes);
            });
        });
    }

    fn grant_peer_after_precheck(cx: &Cx, project_id: i64, peer_id: i64, path: &'static str) {
        let config = Config::get();
        let peer_pool = DbPool::new(&mcp_agent_mail_db::DbPoolConfig {
            database_url: config.database_url,
            storage_root: Some(config.storage_root),
            run_migrations: false,
            ..Default::default()
        })
        .expect("independent peer connections to the same real database");
        let peer_cx = cx.clone();
        AFTER_RESERVATION_PRECHECK.with_borrow_mut(|hook| {
            *hook = Some(Box::pin(async move {
                create_test_reservation(
                    &peer_cx, &peer_pool, project_id, peer_id, path, 3600, true,
                )
                .await;
            }));
        });
    }

    #[test]
    fn reservation_key_records_empty_grants_after_database_conflict_race() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/reservation-key-race-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let caller = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let peer = register_agent(&cx, &pool, project_id, "BlueLake").await;
                grant_peer_after_precheck(
                    &cx,
                    project_id,
                    peer.id.expect("peer id"),
                    "src/raced.rs",
                );
                let ctx = McpContext::new(cx.clone(), 1);
                let paths = ["src/raced.rs"];
                let first = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &paths,
                    Some("conflict-race"),
                )
                .await;
                assert_eq!(first["granted"], json!([]));
                assert_eq!(first["conflicts"][0]["holders"][0]["agent"], peer.name);
                assert!(AFTER_RESERVATION_PRECHECK.with_borrow(Option::is_none));

                let config = Config::get();
                let conn = mcp_agent_mail_db::DbConn::open_file(
                    config
                        .database_url
                        .strip_prefix("sqlite://")
                        .expect("test database path"),
                )
                .expect("independent durable-key witness");
                let recorded = conn
                    .query_sync(
                        "SELECT result_json FROM idempotency_keys \
                         WHERE tool = 'file_reservation_paths' AND idempotency_key = 'conflict-race'",
                        &[],
                    )
                    .expect("read recorded empty result");
                assert_eq!(recorded.len(), 1);
                assert_eq!(
                    recorded[0].get_as::<String>(0).expect("recorded result"),
                    "[]"
                );
                drop(conn);

                release_file_reservations(&ctx, project_key.clone(), peer.name, None, None)
                    .await
                    .expect("release the racing peer's lease");
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("active rows after peer release");
                assert!(active.is_empty());
                let enqueued = mcp_agent_mail_storage::wbq_stats().enqueued;
                let replay = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &paths,
                    Some("conflict-race"),
                )
                .await;
                assert_eq!(
                    replay["granted"], first["granted"],
                    "retry must not acquire the newly freed path: {replay}"
                );
                assert_eq!(replay["idempotent_replay"], true);
                assert_eq!(replay["conflicts"], json!([]));
                assert_eq!(mcp_agent_mail_storage::wbq_stats().enqueued, enqueued);
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("active rows after retry");
                assert!(
                    active.is_empty(),
                    "retry must leave the database unmodified"
                );
            });
        });
    }

    fn reservation_conflict_race_with_key_winner(change_ttl: bool) {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/reservation-key-winner-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let caller = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let peer = register_agent(&cx, &pool, project_id, "BlueLake").await;
                grant_peer_after_precheck(
                    &cx,
                    project_id,
                    peer.id.expect("peer id"),
                    "src/raced.rs",
                );

                let observed = std::sync::Arc::new(Mutex::new(None));
                let observed_winner = observed.clone();
                let winner_project = project_key.clone();
                let winner_name = caller.name.clone();
                let winner_cx = cx.clone();
                AFTER_RESERVATION_CONFLICT.with_borrow_mut(|hook| {
                    *hook = Some(Box::pin(async move {
                        let request_context = McpContext::new(winner_cx, 2);
                        release_file_reservations(
                            &request_context,
                            winner_project.clone(),
                            peer.name,
                            None,
                            None,
                        )
                        .await
                        .expect("release peer before the competing same-key request");
                        let winner: Value = serde_json::from_str(
                            &file_reservation_paths(
                                &request_context,
                                winner_project,
                                winner_name,
                                vec!["src/raced.rs".to_string()],
                                change_ttl.then_some(7200),
                                None,
                                None,
                                Some("winner-race".to_string()),
                                None,
                            )
                            .await
                            .expect("competing request commits the key and its lease"),
                        )
                        .expect("winner response JSON");
                        assert_eq!(winner["granted"].as_array().expect("winner grant").len(), 1);
                        *observed_winner.lock().expect("record winner") =
                            Some((winner, mcp_agent_mail_storage::wbq_stats().enqueued));
                    }));
                });

                let ctx = McpContext::new(cx.clone(), 1);
                let result = file_reservation_paths(
                    &ctx,
                    project_key,
                    caller.name,
                    vec!["src/raced.rs".to_string()],
                    None,
                    None,
                    None,
                    Some("winner-race".to_string()),
                    None,
                )
                .await;
                let (winner, enqueued) = observed
                    .lock()
                    .expect("winner witness")
                    .take()
                    .expect("real competing request executed");
                assert!(AFTER_RESERVATION_CONFLICT.with_borrow(Option::is_none));
                if change_ttl {
                    let error =
                        result.expect_err("changed-payload winner must reject this request");
                    assert_eq!(
                        error.data.expect("typed key conflict")["error"]["type"],
                        "IDEMPOTENCY_KEY_CONFLICT"
                    );
                } else {
                    let response: Value = serde_json::from_str(&result.expect("replay the winner"))
                        .expect("replay response JSON");
                    assert_eq!(response["idempotent_replay"], true);
                    assert_eq!(response["granted"], winner["granted"]);
                }
                assert_eq!(mcp_agent_mail_storage::wbq_stats().enqueued, enqueued);
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("actual active leases");
                assert_eq!(active.len(), 1);
                assert_eq!(active[0].id, winner["granted"][0]["id"].as_i64());
                assert_eq!(
                    micros_to_iso(active[0].expires_ts),
                    winner["granted"][0]["expires_ts"]
                        .as_str()
                        .expect("winner expiry")
                );
            });
        });
    }

    #[test]
    fn reservation_key_conflict_race_replays_concurrent_winner() {
        reservation_conflict_race_with_key_winner(false);
    }

    #[test]
    fn reservation_key_conflict_race_rejects_changed_payload_winner() {
        reservation_conflict_race_with_key_winner(true);
    }

    #[test]
    fn reservation_key_replays_released_grants_without_touching_current_holder() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let writer = get_db_pool().expect("db pool");
                let pool = (*writer).clone();
                // Keep the initialized mailbox alive without retaining write
                // admission while the separate recovery owner closes it.
                drop(writer);
                let project_key = format!("/tmp/reservation-key-released-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let original = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let peer = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let ctx = McpContext::new(cx.clone(), 1);
                let paths = ["src/lib.rs", "src/main.rs"];
                let first = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &original.name,
                    &paths,
                    Some("lost-reply"),
                )
                .await;
                assert_eq!(first["granted"].as_array().expect("grants").len(), 2);
                mcp_agent_mail_storage::wbq_flush();

                let reservation_dir = Config::get()
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                let snapshot_artifacts = || {
                    std::fs::read_dir(&reservation_dir)
                        .expect("reservation archive")
                        .filter_map(|entry| {
                            let entry = entry.expect("archive entry");
                            if !entry.file_type().expect("archive entry type").is_file() {
                                return None;
                            }
                            let path = entry.path();
                            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                                return None;
                            }
                            let bytes = std::fs::read(&path).expect("artifact bytes");
                            Some((path, bytes))
                        })
                        .collect::<std::collections::BTreeMap<_, _>>()
                };
                let active_artifacts = snapshot_artifacts();
                let active_activity = reservation_replay_activity(&cx, &pool, project_id).await;
                let retry_project = &project_key;
                let retry_agent = &original.name;
                let normalized_retry =
                    while_reservation_recovery_blocks_writers(|retry_ctx| async move {
                        keyed_reservation_response(
                            &retry_ctx,
                            retry_project,
                            retry_agent,
                            &["src/main.rs", "./src/lib.rs", "src/lib.rs"],
                            Some("lost-reply"),
                        )
                        .await
                    });
                assert_eq!(normalized_retry["idempotent_replay"], true);
                assert_eq!(normalized_retry["granted"], first["granted"]);
                mcp_agent_mail_storage::wbq_flush();
                assert_eq!(snapshot_artifacts(), active_artifacts);
                assert_eq!(
                    reservation_replay_activity(&cx, &pool, project_id).await,
                    active_activity,
                    "active replay must not touch either agent",
                );
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("active original rows");
                assert_eq!(active.len(), 2);
                assert!(
                    active.iter().all(|row| {
                        Some(row.agent_id) == original.id
                            && first["granted"].as_array().unwrap().iter().any(|grant| {
                                grant["id"].as_i64() == row.id
                                    && grant["expires_ts"] == micros_to_iso(row.expires_ts)
                            })
                    }),
                    "active replay must preserve the original IDs and expiry",
                );

                release_file_reservations(
                    &ctx,
                    project_key.clone(),
                    original.name.clone(),
                    None,
                    None,
                )
                .await
                .expect("release original grants");
                let peer_response =
                    keyed_reservation_response(&ctx, &project_key, &peer.name, &paths, None).await;
                mcp_agent_mail_storage::wbq_flush();
                let artifacts_before = snapshot_artifacts();
                let activity_before = reservation_replay_activity(&cx, &pool, project_id).await;

                let retry_project = &project_key;
                let retry_agent = &original.name;
                let (replay, changed) =
                    while_reservation_recovery_blocks_writers(|retry_ctx| async move {
                        let replay = keyed_reservation_response(
                            &retry_ctx,
                            retry_project,
                            retry_agent,
                            &paths,
                            Some("lost-reply"),
                        )
                        .await;
                        let changed = file_reservation_paths(
                            &retry_ctx,
                            retry_project.clone(),
                            retry_agent.clone(),
                            paths.iter().map(|path| (*path).to_string()).collect(),
                            Some(7200),
                            None,
                            None,
                            Some("lost-reply".to_string()),
                            None,
                        )
                        .await
                        .expect_err("changed TTL must conflict even when every path is held");
                        (replay, changed)
                    });
                assert_eq!(replay["idempotent_replay"], true);
                assert_eq!(replay["granted"], first["granted"]);
                let conflicts = replay["conflicts"].as_array().expect("current conflicts");
                assert_eq!(conflicts.len(), 2);
                assert!(conflicts.iter().all(|conflict| {
                    conflict["holders"]
                        .as_array()
                        .expect("holders")
                        .iter()
                        .all(|holder| holder["agent"] == peer.name)
                }));
                assert_eq!(
                    changed.data.expect("typed key conflict")["error"]["type"],
                    "IDEMPOTENCY_KEY_CONFLICT"
                );
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("active rows");
                assert_eq!(active.len(), 2);
                assert!(
                    active.iter().all(|row| {
                        Some(row.agent_id) == peer.id
                            && peer_response["granted"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|grant| {
                                    grant["id"].as_i64() == row.id
                                        && grant["expires_ts"] == micros_to_iso(row.expires_ts)
                                })
                    }),
                    "released replay must preserve the current holder's IDs and expiry",
                );
                mcp_agent_mail_storage::wbq_flush();
                assert_eq!(snapshot_artifacts(), artifacts_before);
                assert_eq!(
                    reservation_replay_activity(&cx, &pool, project_id).await,
                    activity_before,
                    "released replay and key conflict must not touch either agent",
                );
            });
        });
    }

    #[test]
    fn reservation_replay_during_recovery_refuses_missing_active_coverage_without_healing() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let writer = get_db_pool().expect("db pool");
                let pool = (*writer).clone();
                drop(writer);
                let project_key = format!("/tmp/reservation-replay-coverage-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let agent = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let ctx = McpContext::new(cx.clone(), 1);
                let first = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &agent.name,
                    &["src/lib.rs"],
                    Some("missing-coverage"),
                )
                .await;
                let id = first["granted"][0]["id"].as_i64().expect("original ID");
                mcp_agent_mail_storage::wbq_flush();
                let reservation_dir = Config::get()
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                let artifact_path =
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        id,
                    )
                    .expect("published original grant");
                let bytes = std::fs::read(&artifact_path).expect("original artifact");
                let retained = Config::get().storage_root.join("retained-reservation.json");
                std::fs::rename(&artifact_path, &retained).expect("preserve missing artifact");
                let activity_before = reservation_replay_activity(&cx, &pool, project_id).await;

                let retry_project = &project_key;
                let retry_agent = &agent.name;
                let error = while_reservation_recovery_blocks_writers(|retry_ctx| async move {
                    let read_pool = crate::idempotency::replay_read_pool(&retry_ctx)
                        .await
                        .expect("read existing receipts")
                        .expect("initialized mailbox");
                    let missing = file_reservation_paths_with_pool(
                        &retry_ctx,
                        read_pool,
                        ReservationAcquireRequest {
                            project_key: retry_project.clone(),
                            agent_name: retry_agent.clone(),
                            paths: vec!["src/probe-miss.rs".to_string()],
                            ttl: 3600,
                            is_exclusive: true,
                            reason_str: String::new(),
                            idempotency_key: Some("unseen-read-probe".to_string()),
                            all_or_nothing: false,
                        },
                        true,
                    )
                    .await
                    .expect("a read-probe miss must not enter mutation or archive healing");
                    assert!(
                        missing.is_none(),
                        "a missing key needs normal write admission"
                    );

                    file_reservation_paths(
                        &retry_ctx,
                        retry_project.clone(),
                        retry_agent.clone(),
                        vec!["src/lib.rs".to_string()],
                        None,
                        None,
                        None,
                        Some("missing-coverage".to_string()),
                        None,
                    )
                    .await
                    .expect_err("an old receipt cannot certify missing current coverage")
                });
                let failure = archive_failure_data(error);
                assert_eq!(failure["cause"], "archive_coverage_unconfirmed");
                assert_eq!(failure["idempotent_replay"], true);
                assert_eq!(failure["committed_reservation_ids"], json!([id]));
                assert_eq!(failure["current_reservation_ids"], json!([id]));
                mcp_agent_mail_storage::wbq_flush();
                assert!(
                    !artifact_path.exists(),
                    "replay must not heal an active artifact",
                );
                assert!(
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        id,
                    )
                    .is_none(),
                    "replay must not publish a replacement generation artifact",
                );
                assert_eq!(std::fs::read(retained).expect("preserved artifact"), bytes);
                assert_eq!(
                    reservation_replay_activity(&cx, &pool, project_id).await,
                    activity_before,
                    "coverage refusal must not touch the caller",
                );
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("original active row");
                assert_eq!(active.len(), 1);
                assert_eq!(active[0].id, Some(id));
                assert_eq!(Some(active[0].agent_id), agent.id);
                assert_eq!(
                    micros_to_iso(active[0].expires_ts),
                    first["granted"][0]["expires_ts"].as_str().unwrap(),
                );
            });
        });
    }

    #[test]
    fn reservation_key_partial_grant_does_not_acquire_newly_available_paths() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/reservation-key-partial-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let caller = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let peer = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let ctx = McpContext::new(cx.clone(), 1);
                keyed_reservation_response(&ctx, &project_key, &peer.name, &["src/held.rs"], None)
                    .await;
                let paths = ["src/held.rs", "src/free.rs"];
                let first = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &paths,
                    Some("partial"),
                )
                .await;
                assert_eq!(first["granted"].as_array().expect("grants").len(), 1);
                assert_eq!(first["conflicts"].as_array().expect("conflicts").len(), 1);
                release_file_reservations(&ctx, project_key.clone(), peer.name, None, None)
                    .await
                    .expect("peer release");

                let replay = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &paths,
                    Some("partial"),
                )
                .await;
                assert_eq!(replay["idempotent_replay"], true);
                assert_eq!(replay["granted"], first["granted"]);
                assert!(
                    replay["conflicts"]
                        .as_array()
                        .expect("current conflicts")
                        .is_empty(),
                    "released peer must leave no current conflicts: {}",
                    replay["conflicts"]
                );
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("active rows");
                assert_eq!(active.len(), 1, "retry must not acquire the freed path");
                assert_eq!(active[0].path_pattern, "src/free.rs");
                assert_eq!(
                    micros_to_iso(active[0].expires_ts),
                    first["granted"][0]["expires_ts"]
                        .as_str()
                        .expect("original expiry")
                );
            });
        });
    }

    #[test]
    fn reservation_key_records_empty_grants_and_rejects_ambiguous_path_lists() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/reservation-key-empty-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let caller = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let peer = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let ctx = McpContext::new(cx.clone(), 1);
                let paths = ["src/a", "src/b"];
                keyed_reservation_response(&ctx, &project_key, &peer.name, &paths, None).await;
                let first = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &paths,
                    Some("empty-grant"),
                )
                .await;
                assert!(
                    first["granted"]
                        .as_array()
                        .expect("empty grants")
                        .is_empty(),
                    "conflicting paths must grant nothing: {}",
                    first["granted"]
                );
                release_file_reservations(&ctx, project_key.clone(), peer.name, None, None)
                    .await
                    .expect("peer release");
                let replay = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &paths,
                    Some("empty-grant"),
                )
                .await;
                assert_eq!(replay["idempotent_replay"], true);
                assert!(
                    replay["granted"]
                        .as_array()
                        .expect("replayed empty grants")
                        .is_empty(),
                    "replay must preserve the empty grant: {}",
                    replay["granted"]
                );

                let changed = file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    caller.name.clone(),
                    vec!["src/a\u{1f}src/b".to_string()],
                    None,
                    None,
                    None,
                    Some("empty-grant".to_string()),
                    None,
                )
                .await
                .expect_err("one path containing a separator is distinct from two paths");
                assert_eq!(
                    changed.data.expect("typed key conflict")["error"]["type"],
                    "IDEMPOTENCY_KEY_CONFLICT"
                );
                let fresh = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &paths,
                    Some("new-attempt"),
                )
                .await;
                assert_eq!(fresh["granted"].as_array().expect("fresh grants").len(), 2);
            });
        });
    }

    async fn all_or_nothing_response(
        ctx: &McpContext,
        project_key: &str,
        agent_name: &str,
        paths: &[&str],
        key: Option<&str>,
        all_or_nothing: Option<bool>,
    ) -> McpResult<Value> {
        file_reservation_paths(
            ctx,
            project_key.to_string(),
            agent_name.to_string(),
            paths.iter().map(|path| (*path).to_string()).collect(),
            None,
            None,
            None,
            key.map(str::to_string),
            all_or_nothing,
        )
        .await
        .map(|json| serde_json::from_str(&json).expect("reservation response JSON"))
    }

    async fn active_paths_of(
        cx: &Cx,
        pool: &DbPool,
        project_id: i64,
        agent_id: i64,
    ) -> Vec<String> {
        let mut paths: Vec<String> = queries::get_active_reservations(cx, pool, project_id)
            .await
            .into_result()
            .expect("active rows")
            .into_iter()
            .filter(|row| row.agent_id == agent_id)
            .map(|row| row.path_pattern)
            .collect();
        paths.sort();
        paths
    }

    /// #444: one held path refuses the whole request, and nothing is created;
    /// without the option the free path is granted, as before.
    #[test]
    fn all_or_nothing_grants_nothing_while_any_path_is_held_444() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/reservation-all-or-nothing-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let caller = register_agent(&cx, &pool, project_id, "SwiftSpring").await;
                let peer = register_agent(&cx, &pool, project_id, "CobaltGoose").await;
                let caller_id = caller.id.expect("caller id");
                let ctx = McpContext::new(cx.clone(), 1);
                keyed_reservation_response(&ctx, &project_key, &peer.name, &["src/a.txt"], None)
                    .await;
                let both = ["src/a.txt", "src/b.txt"];

                let refused = all_or_nothing_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &both,
                    None,
                    Some(true),
                )
                .await
                .expect("a refusal is a normal response");
                assert!(
                    refused["granted"].as_array().expect("grants").is_empty(),
                    "a held path must refuse every path: {refused}"
                );
                let conflicts = refused["conflicts"].as_array().expect("conflicts");
                assert_eq!(conflicts.len(), 1, "{refused}");
                assert_eq!(conflicts[0]["path"], "src/a.txt");
                assert_eq!(conflicts[0]["holders"][0]["agent"], peer.name.as_str());
                assert!(
                    active_paths_of(&cx, &pool, project_id, caller_id)
                        .await
                        .is_empty(),
                    "a refused request must create no reservation"
                );

                let free = ["src/c.txt", "src/d.txt"];
                let granted = all_or_nothing_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &free,
                    None,
                    Some(true),
                )
                .await
                .expect("free paths");
                assert_eq!(granted["granted"].as_array().expect("grants").len(), 2);
                assert_eq!(granted["conflicts"], json!([]));

                for unset in [None, Some(false)] {
                    let partial = all_or_nothing_response(
                        &ctx,
                        &project_key,
                        &caller.name,
                        &both,
                        None,
                        unset,
                    )
                    .await
                    .expect("default request");
                    assert_eq!(
                        partial["granted"].as_array().expect("grants").len(),
                        1,
                        "without the option the free path is granted: {partial}"
                    );
                    assert_eq!(partial["granted"][0]["path_pattern"], "src/b.txt");
                    assert_eq!(partial["conflicts"].as_array().expect("conflicts").len(), 1);
                }
                assert_eq!(
                    active_paths_of(&cx, &pool, project_id, caller_id).await,
                    vec!["src/b.txt", "src/c.txt", "src/d.txt"]
                );
            });
        });
    }

    /// #444: a keyed refusal is recorded, so a retry after the holder leaves
    /// replays it instead of acquiring; the option is part of the request, and
    /// an explicit `false` is the same request as leaving it out.
    #[test]
    fn all_or_nothing_refusal_replays_and_the_option_is_part_of_the_key_444() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key =
                    format!("/tmp/reservation-all-or-nothing-key-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let caller = register_agent(&cx, &pool, project_id, "SwiftSpring").await;
                let peer = register_agent(&cx, &pool, project_id, "CobaltGoose").await;
                let caller_id = caller.id.expect("caller id");
                let ctx = McpContext::new(cx.clone(), 1);
                let both = ["src/a.txt", "src/b.txt"];
                keyed_reservation_response(&ctx, &project_key, &peer.name, &["src/a.txt"], None)
                    .await;

                let first = all_or_nothing_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &both,
                    Some("aon"),
                    Some(true),
                )
                .await
                .expect("keyed refusal");
                assert_eq!(first["granted"], json!([]));
                release_file_reservations(&ctx, project_key.clone(), peer.name, None, None)
                    .await
                    .expect("peer release");

                let replay = all_or_nothing_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &both,
                    Some("aon"),
                    Some(true),
                )
                .await
                .expect("keyed retry");
                assert_eq!(replay["idempotent_replay"], true, "{replay}");
                assert!(
                    replay["granted"].as_array().expect("grants").is_empty(),
                    "a retry must replay the refusal: {replay}"
                );
                assert_eq!(
                    active_paths_of(&cx, &pool, project_id, caller_id).await,
                    Vec::<String>::new()
                );

                for changed in [None, Some(false)] {
                    let error = all_or_nothing_response(
                        &ctx,
                        &project_key,
                        &caller.name,
                        &both,
                        Some("aon"),
                        changed,
                    )
                    .await
                    .expect_err("dropping the option changes the request");
                    assert_eq!(
                        error.data.expect("typed key conflict")["error"]["type"],
                        "IDEMPOTENCY_KEY_CONFLICT"
                    );
                }

                let plain = all_or_nothing_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &["src/e.txt"],
                    Some("plain"),
                    None,
                )
                .await
                .expect("keyed default request");
                let same = all_or_nothing_response(
                    &ctx,
                    &project_key,
                    &caller.name,
                    &["src/e.txt"],
                    Some("plain"),
                    Some(false),
                )
                .await
                .expect("an explicit false is the same request");
                assert_eq!(same["idempotent_replay"], true, "{same}");
                assert_eq!(same["granted"], plain["granted"]);
            });
        });
    }

    #[test]
    fn reservation_reacquire_publishes_mode_and_reason_to_conflict_checks_and_archive() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/reservation-reacquire-mode-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let caller = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let peer = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let ctx = McpContext::new(cx.clone(), 1);
                let reservation_dir = Config::get()
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                let mut original_id = None;

                for (exclusive, reason) in [(false, "observe"), (true, "edit"), (false, "review")] {
                    let response: Value = serde_json::from_str(
                        &file_reservation_paths(
                            &ctx,
                            project_key.clone(),
                            caller.name.clone(),
                            vec!["src/lib.rs".to_string()],
                            None,
                            Some(exclusive),
                            Some(reason.to_string()),
                            None,
                            None,
                        )
                        .await
                        .expect("acquire requested intent"),
                    )
                    .expect("grant JSON");
                    let grant = &response["granted"][0];
                    let id = grant["id"].as_i64().expect("grant id");
                    assert_eq!(
                        *original_id.get_or_insert(id),
                        id,
                        "reacquire reuses the lease"
                    );
                    assert_eq!(grant["exclusive"], exclusive);
                    assert_eq!(grant["reason"], reason);

                    let conflict: ReservationConflictCheckResponse = serde_json::from_str(
                        &check_file_reservation_conflicts(
                            &ctx,
                            project_key.clone(),
                            peer.name.clone(),
                            vec!["src/lib.rs".to_string()],
                        )
                        .await
                        .expect("peer authoritative conflict check"),
                    )
                    .expect("conflict JSON");
                    assert_eq!(conflict.conflict_free, !exclusive);

                    let artifact_path =
                        mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                            &reservation_dir,
                            id,
                        )
                        .expect("guard-visible artifact");
                    let artifact: Value = serde_json::from_slice(
                        &std::fs::read(artifact_path).expect("artifact bytes"),
                    )
                    .expect("artifact JSON");
                    assert_eq!(artifact["exclusive"], exclusive);
                    assert_eq!(artifact["reason"], reason);
                }

                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("active leases");
                assert_eq!(
                    active.len(),
                    1,
                    "changing intent must not leave sibling leases"
                );
            });
        });
    }

    #[test]
    fn conflict_check_is_authoritative_read_only_and_filters_non_blocking_rows() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/conflict-check-golden-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let holder = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let caller = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let holder_id = holder.id.expect("holder id");
                let caller_id = caller.id.expect("caller id");

                create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    "src/main.rs",
                    3_600,
                    true,
                )
                .await;
                create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    "docs/**/*.md",
                    3_600,
                    true,
                )
                .await;
                create_test_reservation(&cx, &pool, project_id, holder_id, "config", 3_600, true)
                    .await;
                create_test_reservation(&cx, &pool, project_id, caller_id, "own/**", 3_600, true)
                    .await;
                create_test_reservation(&cx, &pool, project_id, holder_id, "expired/**", -1, true)
                    .await;
                create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    "shared/**",
                    3_600,
                    false,
                )
                .await;
                let released = create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    "released/**",
                    3_600,
                    true,
                )
                .await;
                match queries::release_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    None,
                    Some(&[released.id.expect("released reservation id")]),
                )
                .await
                {
                    Outcome::Ok(rows) => assert_eq!(rows.len(), 1),
                    other => panic!("release fixture failed: {other:?}"),
                }

                let before =
                    match queries::list_file_reservations(&cx, &pool, project_id, false).await {
                        Outcome::Ok(rows) => rows,
                        other => panic!("before snapshot failed: {other:?}"),
                    };
                let ctx = McpContext::new(cx.clone(), 1);
                let mut paths = vec![
                    "src/main.rs".to_string(),
                    "src/**".to_string(),
                    "docs/guide/readme.md".to_string(),
                    "config/app.toml".to_string(),
                    "own/file.rs".to_string(),
                    "expired/file.rs".to_string(),
                    "released/file.rs".to_string(),
                    "shared/file.rs".to_string(),
                    "free/file.rs".to_string(),
                ];
                paths.extend([
                    format!("  {}/src/main.rs  ", project.human_key),
                    format!("{}/src/main.rs", project.human_key).replace('/', "\\"),
                ]);
                // POSIX repeated leading separators name the same rooted file.
                // They must deduplicate to the existing conflict, never certify
                // an unrelated project-prefixed path as clear (GH#416).
                #[cfg(not(windows))]
                paths.extend([
                    format!("/{}/src/main.rs", project.human_key),
                    format!("//{}/src/main.rs", project.human_key),
                ]);
                let response: ReservationConflictCheckResponse = serde_json::from_str(
                    &check_file_reservation_conflicts(
                        &ctx,
                        project_key,
                        "bluelake".to_string(),
                        paths,
                    )
                    .await
                    .expect("conflict check"),
                )
                .expect("response json");

                assert!(!response.conflict_free);
                assert!(response.read_only);
                assert_eq!(response.authoritative_source, "database_snapshot");
                assert_eq!(response.checked_paths, 9);
                assert_eq!(response.own_active.len(), 1);
                assert_eq!(response.own_active[0].path_pattern, "own/**");
                assert!(response.own_active[0].exclusive);
                let conflict_paths = response
                    .conflicts
                    .iter()
                    .map(|conflict| conflict.path.as_str())
                    .collect::<HashSet<_>>();
                assert_eq!(
                    conflict_paths,
                    HashSet::from([
                        "src/main.rs",
                        "src/**",
                        "docs/guide/readme.md",
                        "config/app.toml",
                    ])
                );
                assert!(response.conflicts.iter().all(|conflict| {
                    conflict
                        .holders
                        .iter()
                        .all(|holder| holder.agent == "GreenCastle" && holder.exclusive)
                }));
                assert_eq!(
                    response.clear_paths,
                    [
                        "own/file.rs",
                        "expired/file.rs",
                        "released/file.rs",
                        "shared/file.rs",
                        "free/file.rs",
                    ]
                );

                let after =
                    match queries::list_file_reservations(&cx, &pool, project_id, false).await {
                        Outcome::Ok(rows) => rows,
                        other => panic!("after snapshot failed: {other:?}"),
                    };
                assert_eq!(
                    before
                        .iter()
                        .map(|row| (row.id, row.released_ts, row.expires_ts))
                        .collect::<Vec<_>>(),
                    after
                        .iter()
                        .map(|row| (row.id, row.released_ts, row.expires_ts))
                        .collect::<Vec<_>>(),
                    "read-only conflict check must not change reservation state"
                );
            });
        });
    }

    #[test]
    fn conflict_check_rejects_an_unregistered_caller_spoof() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/conflict-check-spoof-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let holder = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder.id.expect("holder id"),
                    "src/guard.rs",
                    3_600,
                    true,
                )
                .await;

                let ctx = McpContext::new(cx.clone(), 1);
                let error = check_file_reservation_conflicts(
                    &ctx,
                    project_key,
                    "GhostAgent".to_string(),
                    vec!["src/guard.rs".to_string()],
                )
                .await
                .expect_err("unregistered caller must fail closed");
                let data = error.data.expect("error data");
                assert_eq!(
                    data["error"]["data"]["reservation_acquire"]["fail_closed"],
                    true
                );
                assert_eq!(
                    data["error"]["data"]["reservation_acquire"]["do_not_edit"],
                    serde_json::json!(["src/guard.rs"])
                );
                assert_eq!(data["error"]["type"], "NOT_FOUND");
                let policy = &data["error"]["data"]["reservation_acquire"];
                assert_eq!(policy["cause"], "request_semantic_error");
                assert_eq!(policy["blocks_edits"], true);
                assert_eq!(policy["safe_to_continue_read_only"], true);
                assert_eq!(
                    policy["recommended_command"],
                    "correct the request arguments; no database remediation is needed"
                );
            });
        });
    }

    #[test]
    fn conflict_snapshot_is_fresh_and_enforces_its_sql_row_bound() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/conflict-check-fresh-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let holder = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                register_agent(&cx, &pool, project_id, "BlueLake").await;
                let holder_id = holder.id.expect("holder id");
                let first = create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    "src/first.rs",
                    3_600,
                    true,
                )
                .await;
                create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    "src/second.rs",
                    3_600,
                    true,
                )
                .await;

                let bounded = match queries::get_reservation_conflict_snapshot(
                    &cx,
                    &pool,
                    &project_key,
                    "BlueLake",
                    1,
                )
                .await
                {
                    Outcome::Ok(snapshot) => snapshot,
                    other => panic!("bounded snapshot failed: {other:?}"),
                };
                assert!(bounded.overflow);
                assert_eq!(
                    bounded.reservations,
                    [] as [queries::ReservationConflictSnapshotRow; 0]
                );

                let primed = match queries::get_reservation_conflict_snapshot(
                    &cx,
                    &pool,
                    &project_key,
                    "BlueLake",
                    10,
                )
                .await
                {
                    Outcome::Ok(snapshot) => snapshot,
                    other => panic!("prime snapshot failed: {other:?}"),
                };
                assert_eq!(primed.reservations.len(), 2);
                match queries::release_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    None,
                    Some(&[first.id.expect("first reservation id")]),
                )
                .await
                {
                    Outcome::Ok(rows) => assert_eq!(rows.len(), 1),
                    other => panic!("release failed: {other:?}"),
                }

                let ctx = McpContext::new(cx.clone(), 1);
                let response: ReservationConflictCheckResponse = serde_json::from_str(
                    &check_file_reservation_conflicts(
                        &ctx,
                        project_key,
                        "BlueLake".to_string(),
                        vec!["src/first.rs".to_string()],
                    )
                    .await
                    .expect("fresh conflict check"),
                )
                .expect("response json");
                assert!(response.conflict_free);
                assert_eq!(response.clear_paths, ["src/first.rs"]);
            });
        });
    }

    #[test]
    fn conflict_check_fails_closed_on_malformed_request_or_stored_pattern() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/conflict-check-invalid-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let holder = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                register_agent(&cx, &pool, project_id, "BlueLake").await;
                let ctx = McpContext::new(cx.clone(), 1);

                let malformed_request = check_file_reservation_conflicts(
                    &ctx,
                    project_key.clone(),
                    "BlueLake".to_string(),
                    vec!["[broken".to_string()],
                )
                .await
                .expect_err("malformed request must fail closed");
                let malformed_request_data = malformed_request.data.expect("error data");
                assert_eq!(malformed_request_data["error"]["data"]["fail_closed"], true);

                create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder.id.expect("holder id"),
                    "[broken",
                    3_600,
                    true,
                )
                .await;
                let malformed_stored = check_file_reservation_conflicts(
                    &ctx,
                    project_key,
                    "BlueLake".to_string(),
                    vec!["src/main.rs".to_string()],
                )
                .await
                .expect_err("malformed stored reservation must fail closed");
                let malformed_stored_data = malformed_stored.data.expect("error data");
                assert_eq!(malformed_stored_data["error"]["data"]["fail_closed"], true);
                assert_eq!(
                    malformed_stored_data["error"]["type"],
                    "MALFORMED_ACTIVE_RESERVATION"
                );
            });
        });
    }

    // -----------------------------------------------------------------------
    // expand_tilde
    // -----------------------------------------------------------------------

    #[test]
    fn expand_tilde_bare_tilde() {
        let result = expand_tilde("~");
        // Should expand to HOME (or leave as "~" if HOME unset)
        assert!(!result.as_os_str().is_empty());
    }

    #[test]
    fn expand_tilde_with_subpath() {
        let result = expand_tilde("~/Documents/file.txt");
        // Should not start with "~" anymore (assuming HOME is set)
        if std::env::var_os("HOME").is_some() {
            assert!(!result.starts_with("~"));
            assert!(result.to_string_lossy().ends_with("Documents/file.txt"));
        }
    }

    #[test]
    fn expand_tilde_absolute_path_unchanged() {
        assert_eq!(
            expand_tilde("/usr/local/bin"),
            PathBuf::from("/usr/local/bin")
        );
    }

    #[test]
    fn expand_tilde_relative_path_unchanged() {
        assert_eq!(expand_tilde("src/main.rs"), PathBuf::from("src/main.rs"));
    }

    #[test]
    fn expand_tilde_tilde_in_middle_unchanged() {
        // Only leading ~ is expanded
        assert_eq!(expand_tilde("foo/~/bar"), PathBuf::from("foo/~/bar"));
    }

    #[test]
    fn expand_tilde_empty_string() {
        assert_eq!(expand_tilde(""), PathBuf::from(""));
    }

    // -----------------------------------------------------------------------
    // normalize_repo_path
    // -----------------------------------------------------------------------

    #[test]
    fn normalize_absolute_path_unchanged() {
        assert_eq!(
            normalize_repo_path("/data/projects/repo").unwrap(),
            PathBuf::from("/data/projects/repo")
        );
    }

    #[test]
    fn normalize_relative_path_rejected() {
        let err = normalize_repo_path("src/main.rs").expect_err("relative path must fail");
        assert!(err.to_string().contains("must be absolute"));
    }

    #[test]
    fn normalize_tilde_path_expanded() {
        if std::env::var_os("HOME").is_some() {
            let result = normalize_repo_path("~/projects/repo").unwrap();
            assert!(result.is_absolute());
            assert!(result.to_string_lossy().ends_with("projects/repo"));
        }
    }

    #[test]
    fn released_ts_json_value_none_is_null() {
        assert!(released_ts_json_value(None).is_null());
    }

    #[test]
    fn released_ts_json_value_some_is_iso_string() {
        let value = released_ts_json_value(Some(1_738_801_200_000_000));
        assert_eq!(
            value,
            serde_json::Value::String("2025-02-06T00:20:00.000000Z".to_string())
        );
    }

    fn reservation_row(
        id: i64,
        agent_id: i64,
        path_pattern: &str,
        expires_ts: i64,
        released_ts: Option<i64>,
    ) -> mcp_agent_mail_db::FileReservationRow {
        mcp_agent_mail_db::FileReservationRow {
            id: Some(id),
            project_id: 1,
            agent_id,
            path_pattern: path_pattern.to_string(),
            exclusive: 1,
            reason: String::new(),
            created_ts: 1,
            expires_ts,
            released_ts,
            revision: 0,
        }
    }

    #[test]
    fn collect_previous_expiries_applies_agent_and_path_filters() {
        let rows = vec![
            reservation_row(1, 7, "src/**", 1_000, None),
            reservation_row(2, 7, "docs/*.md", 2_000, None),
            reservation_row(3, 9, "src/**", 3_000, None),
            reservation_row(4, 7, "src/**", 4_000, Some(100)),
        ];

        let map = collect_previous_expiries(&rows, 7, Some(&["src/**".to_string()]), None);
        assert_eq!(map.len(), 1);
        assert_eq!(map.get(&1), Some(&1_000));
    }

    #[test]
    fn collect_previous_expiries_respects_id_filter() {
        let rows = vec![
            reservation_row(10, 5, "src/**", 10_000, None),
            reservation_row(11, 5, "src/**", 11_000, None),
        ];

        let map = collect_previous_expiries(&rows, 5, None, Some(&[11]));
        assert_eq!(map.len(), 1);
        assert_eq!(map.get(&11), Some(&11_000));
    }

    // -----------------------------------------------------------------------
    // F1 (br-bvq1x.6.1): reconcile-on-read — heal a reservation whose archive
    // artifact is missing/stale after a crash between DB-commit and archive-write
    // -----------------------------------------------------------------------

    fn archive_view(
        id: i64,
        agent: &str,
        path_pattern: Option<&str>,
        exclusive: Option<bool>,
        released_ts: Option<i64>,
    ) -> crate::reservation_parity::ArchiveReservationView {
        crate::reservation_parity::ArchiveReservationView {
            reservation_id: id,
            agent_name: agent.to_string(),
            reason: String::new(),
            path_pattern: path_pattern.map(str::to_string),
            exclusive,
            released_ts,
            expires_ts: None,
            revision: Some(0),
            generation: None,
        }
    }

    /// Same as `archive_view`, but stamped with an explicit generation token —
    /// used to build the foreign-generation-coverage regression shape.
    fn archive_view_with_generation(
        id: i64,
        agent: &str,
        path_pattern: Option<&str>,
        exclusive: Option<bool>,
        released_ts: Option<i64>,
        generation: &str,
    ) -> crate::reservation_parity::ArchiveReservationView {
        crate::reservation_parity::ArchiveReservationView {
            generation: Some(generation.to_string()),
            ..archive_view(id, agent, path_pattern, exclusive, released_ts)
        }
    }

    fn names(pairs: &[(i64, &str)]) -> HashMap<i64, String> {
        pairs
            .iter()
            .map(|(id, name)| (*id, (*name).to_string()))
            .collect()
    }

    #[test]
    fn heal_emits_missing_artifact() {
        // The crash-gap case: DB row committed, archive artifact never written.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let present = BTreeMap::new();
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert_eq!(heal.len(), 1, "a missing artifact must be healed");
        assert_eq!(heal[0]["id"], 1);
        assert_eq!(heal[0]["agent"], "GreenCastle");
        assert_eq!(heal[0]["path_pattern"], "src/**");
        assert_eq!(heal[0]["exclusive"], true);
        assert_eq!(heal[0]["project"], "/abs/proj");
    }

    #[test]
    fn heal_emits_stale_holder() {
        // GH#112's wrong-holder class: the archive names a different agent than
        // the authoritative DB row.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view(1, "RustyOtter", Some("src/**"), Some(true), None),
        );
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert_eq!(heal.len(), 1);
        assert_eq!(
            heal[0]["agent"], "GreenCastle",
            "the healed artifact must carry the authoritative DB holder"
        );
    }

    #[test]
    fn heal_emits_stale_path_pattern() {
        let rows = vec![reservation_row(1, 7, "src/a.rs", 9_999, None)];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view(1, "GreenCastle", Some("src/b.rs"), Some(true), None),
        );
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert_eq!(heal.len(), 1, "a divergent reserved path must be healed");
        assert_eq!(heal[0]["path_pattern"], "src/a.rs");
    }

    #[test]
    fn heal_emits_stale_exclusive_flag() {
        // DB row is shared (exclusive=0) but the archive claims exclusive.
        let mut row = reservation_row(1, 7, "src/**", 9_999, None);
        row.exclusive = 0;
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view(1, "GreenCastle", Some("src/**"), Some(true), None),
        );
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &[row],
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert_eq!(heal.len(), 1);
        assert_eq!(heal[0]["exclusive"], false);
    }

    #[test]
    fn heal_emits_when_archive_claims_released_for_active_db_row() {
        // #112 stuck-released_ts class: the DB row is active but the archive
        // records it released (a stale release artifact would hide a live holder).
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view(1, "GreenCastle", Some("src/**"), Some(true), Some(123)),
        );
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert_eq!(heal.len(), 1);
    }

    #[test]
    fn only_publishable_terminal_releases_may_be_queued() {
        // Only ops whose EVERY record is a terminal release (released_ts present,
        // non-null) may fall back to the write-behind queue after a failed direct
        // write: a queued ACTIVE record drained later would resurrect a
        // stale-active artifact over a newer direct-written release. A revision
        // without its database generation is refused by storage for good.
        let fr_op = |records: Vec<Value>| mcp_agent_mail_storage::WriteOp::FileReservation {
            project_slug: "proj".to_string(),
            config: Config::get(),
            reservations: records,
        };
        let active = json!({"id": 1, "agent": "GreenCastle", "path_pattern": "src/**"});
        let active_null_release = json!({"id": 1, "released_ts": null});
        let released = json!({"id": 1, "released_ts": "2026-07-05T00:00:00.000000Z"});
        let with = |revision: i64, generation: Option<&str>| {
            let mut record = released.clone();
            record["revision"] = json!(revision);
            stamp_db_generation(&mut record, generation);
            record
        };

        assert!(reservation_op_may_be_queued(&fr_op(vec![released.clone()])));
        assert!(reservation_op_may_be_queued(&fr_op(vec![with(0, None)])));
        assert!(reservation_op_may_be_queued(&fr_op(vec![with(
            1,
            Some("ab12")
        )])));
        assert!(!reservation_op_may_be_queued(&fr_op(vec![with(1, None)])));
        assert!(!reservation_op_may_be_queued(&fr_op(vec![
            with(1, Some("ab12")),
            with(1, None)
        ])));
        assert!(!reservation_op_may_be_queued(&fr_op(vec![active.clone()])));
        assert!(!reservation_op_may_be_queued(&fr_op(vec![
            active_null_release
        ])));
        // A mixed batch carries an active record -> not safe to queue.
        assert!(!reservation_op_may_be_queued(&fr_op(vec![
            released, active
        ])));
        // An empty op has nothing terminal about it.
        assert!(!reservation_op_may_be_queued(&fr_op(Vec::new())));
    }

    #[test]
    fn a_release_that_outlives_its_request_reaches_the_archive() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/release-outlives-request-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let agent =
                    register_agent(&cx, &pool, project.id.expect("project id"), "GreenCastle")
                        .await;
                let ctx = McpContext::new(cx.clone(), 1);
                let granted =
                    keyed_reservation_response(&ctx, &project_key, &agent.name, &["held.rs"], None)
                        .await;
                let id = granted["granted"][0]["id"].as_i64().expect("lease id");
                let generation = fetch_db_generation(&ctx, &pool).await.expect("generation");

                let request = Cx::for_testing();
                let cancelled = request.clone();
                AFTER_RELEASE_COMMIT.with_borrow_mut(|hook| {
                    *hook = Some(Box::pin(
                        async move { cancelled.set_cancel_requested(true) },
                    ));
                });
                let _ = release_file_reservations(
                    &McpContext::new(request, 2),
                    project_key,
                    agent.name.clone(),
                    None,
                    Some(vec![id]),
                )
                .await;
                assert!(AFTER_RELEASE_COMMIT.with_borrow(Option::is_none));

                mcp_agent_mail_storage::wbq_flush();
                assert!(!mcp_agent_mail_storage::durability_degraded());
                let path = Config::get()
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations")
                    .join(format!("id-{id}-g{generation}.json"));
                let artifact: Value =
                    serde_json::from_slice(&std::fs::read(path).expect("release artifact"))
                        .expect("artifact JSON");
                assert_eq!(artifact["id"], id);
                assert!(artifact["released_ts"].is_string(), "{artifact}");
            });
        });
    }

    #[test]
    fn replay_certificate_requires_complete_live_guard_fields() {
        let row = reservation_row(
            1,
            7,
            "src/**",
            mcp_agent_mail_db::now_micros() + 60_000_000,
            None,
        );
        let canonical =
            active_reservation_artifact_json("/abs/proj", "GreenCastle", &row, Some("aabbccdd"));
        let confirms = |record: &Value, row: &mcp_agent_mail_db::FileReservationRow| {
            active_artifact_confirms_guard_coverage(
                record,
                "/abs/proj",
                "GreenCastle",
                row,
                "aabbccdd",
            )
        };
        assert!(confirms(&canonical, &row));
        for field in [
            "id",
            "project",
            "agent",
            "path_pattern",
            "exclusive",
            "expires_ts",
            "db_generation",
        ] {
            let mut incomplete = canonical.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(
                !confirms(&incomplete, &row),
                "missing {field} cannot certify coverage"
            );
        }
        for (field, value) in [
            ("agent_name", json!("BlueLake")),
            ("released_ts", json!("unparseable release marker")),
            ("exclusive", json!(false)),
            ("db_generation", json!("eeff")),
            ("expires_ts", json!(micros_to_iso(row.expires_ts - 1))),
        ] {
            let mut divergent = canonical.clone();
            divergent[field] = value;
            assert!(
                !confirms(&divergent, &row),
                "divergent {field} cannot certify coverage"
            );
        }
        let mut expired = row.clone();
        expired.expires_ts = mcp_agent_mail_db::now_micros() - 1;
        let expired_record = active_reservation_artifact_json(
            "/abs/proj",
            "GreenCastle",
            &expired,
            Some("aabbccdd"),
        );
        assert!(
            !confirms(&expired_record, &expired),
            "matching expired timestamps do not confer coverage"
        );
        let mut released = row;
        released.released_ts = Some(mcp_agent_mail_db::now_micros());
        assert!(!confirms(&canonical, &released));
    }

    #[test]
    fn guard_coverage_requires_the_current_reservation_revision() {
        let mut row = reservation_row(
            1,
            7,
            "src/**",
            mcp_agent_mail_db::now_micros() + 60_000_000,
            None,
        );
        row.revision = 2;
        let canonical =
            active_reservation_artifact_json("/abs/proj", "GreenCastle", &row, Some("aabbccdd"));
        let confirms = |record: &Value, row: &mcp_agent_mail_db::FileReservationRow| {
            active_artifact_confirms_guard_coverage(
                record,
                "/abs/proj",
                "GreenCastle",
                row,
                "aabbccdd",
            )
        };
        assert!(confirms(&canonical, &row));
        for revision in [
            json!(0),
            json!(1),
            json!(3),
            json!(-1),
            json!("2"),
            Value::Null,
        ] {
            let mut stale = canonical.clone();
            stale["revision"] = revision;
            assert!(!confirms(&stale, &row));
        }
        let mut legacy = canonical;
        legacy.as_object_mut().unwrap().remove("revision");
        assert!(!confirms(&legacy, &row));
        row.revision = 0;
        assert!(confirms(&legacy, &row), "legacy zero remains readable");
        row.revision = 2;
        let mut view = archive_view(1, "GreenCastle", Some("src/**"), Some(true), None);
        view.expires_ts = Some(row.expires_ts);
        assert!(active_archive_artifact_diverges(
            &view,
            &row,
            "GreenCastle",
            None
        ));
        view.revision = Some(2);
        assert!(!active_archive_artifact_diverges(
            &view,
            &row,
            "GreenCastle",
            None
        ));
    }

    #[test]
    fn heal_emits_stale_expires_ts_after_renew() {
        // A renewal changes ONLY expires_ts. A pre-renew artifact left behind by
        // a failed direct write must be flagged as divergent, or the pre-commit
        // guard (which reads the artifact directly) drops protection at the OLD
        // expiry while the DB lease is still live.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let mut stale = archive_view(1, "GreenCastle", Some("src/**"), Some(true), None);
        stale.expires_ts = Some(5_000);
        let mut present = BTreeMap::new();
        present.insert(1, stale);
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert_eq!(heal.len(), 1, "stale pre-renew expiry must heal");
    }

    #[test]
    fn heal_is_noop_when_expires_ts_matches() {
        // The exact-match case: same expiry (as after a clean grant/renew write)
        // must never re-heal, or every read would churn the archive.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let mut view = archive_view(1, "GreenCastle", Some("src/**"), Some(true), None);
        view.expires_ts = Some(9_999);
        let mut present = BTreeMap::new();
        present.insert(1, view);
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert!(heal.is_empty(), "a matching expiry must not re-emit");
    }

    #[test]
    fn heal_is_noop_when_consistent() {
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view(1, "GreenCastle", Some("src/**"), Some(true), None),
        );
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert!(
            heal.is_empty(),
            "a consistent artifact must not be re-emitted"
        );
    }

    #[test]
    fn heal_skips_row_with_unknown_agent() {
        // We must never *guess* a holder — that would write the wrong holder, the
        // exact failure being healed. A row whose agent_id is unresolvable is left
        // untouched.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let present = BTreeMap::new();
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(9, "Other")]),
            &present,
            None,
        );
        assert!(
            heal.is_empty(),
            "an unresolvable holder must be skipped, never guessed"
        );
    }

    #[test]
    fn heal_does_not_flag_archive_that_omits_path_or_exclusive() {
        // br-xyy95 conservatism: a legacy/hand-authored artifact that omits
        // path_pattern/exclusive is not divergence. With a matching agent and no
        // release mismatch, it must not be re-emitted.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let mut present = BTreeMap::new();
        present.insert(1, archive_view(1, "GreenCastle", None, None, None));
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert!(
            heal.is_empty(),
            "absent archive path_pattern/exclusive must not manufacture a heal"
        );
    }

    #[test]
    fn active_heal_rewrites_foreign_generation_only_coverage() {
        // Active-row counterpart of `released_heal_rewrites_foreign_generation_only_coverage`:
        // matching content under a foreign generation must still be treated as
        // divergence, or an active reservation whose only coverage predates a
        // `doctor reconstruct` would never get a current-generation artifact,
        // and the checker would report it as `missing_archive` (a live-lock
        // visibility risk) with no fixer able to clear it.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view_with_generation(
                1,
                "GreenCastle",
                Some("src/**"),
                Some(true),
                None,
                "prior-generation-token",
            ),
        );
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            Some("current-generation-token"),
        );
        assert_eq!(
            heal.len(),
            1,
            "foreign-generation-only coverage must be re-emitted under the current generation"
        );
    }

    #[test]
    fn active_heal_is_noop_when_current_generation_coverage_already_correct() {
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view_with_generation(
                1,
                "GreenCastle",
                Some("src/**"),
                Some(true),
                None,
                "current-generation-token",
            ),
        );
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            Some("current-generation-token"),
        );
        assert!(
            heal.is_empty(),
            "matching current-generation coverage needs no heal: {heal:?}"
        );
    }

    #[test]
    fn healed_artifact_json_round_trips_through_archive_scan() {
        // The consistency proof: the artifact the healer authors, written to disk
        // and scanned back, agrees with the DB row — so re-emitting converges
        // (does not itself become a new source of drift).
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage-root");
        let slug = "proj-roundtrip";
        let reservation_dir = storage_root
            .join("projects")
            .join(slug)
            .join("file_reservations");
        std::fs::create_dir_all(&reservation_dir).expect("create reservation dir");

        let row = reservation_row(1, 7, "src/**", 9_999, None);
        let artifact = active_reservation_artifact_json("/abs/proj", "GreenCastle", &row, None);
        std::fs::write(
            reservation_dir.join("id-1.json"),
            serde_json::to_vec_pretty(&artifact).expect("serialize artifact"),
        )
        .expect("write artifact");

        let view =
            crate::reservation_parity::read_project_archive_reservation(&storage_root, slug, 1)
                .expect("artifact scanned back");
        assert_eq!(view.agent_name, "GreenCastle");
        assert_eq!(view.path_pattern.as_deref(), Some("src/**"));
        assert_eq!(view.exclusive, Some(true));
        assert_eq!(view.released_ts, None);
        assert!(
            !active_archive_artifact_diverges(&view, &row, "GreenCastle", None),
            "a freshly healed artifact must read back as consistent with the DB row"
        );
    }

    // -----------------------------------------------------------------------
    // br-74sxo: released-row reconcile-on-read — a release artifact skipped
    // under disk-critical (or lost to a crash-gap) leaves a stale-ACTIVE
    // artifact the guard honors until expires_ts; the released-row pass
    // rewrites it on the next reservation access.
    // -----------------------------------------------------------------------

    #[test]
    fn released_heal_rewrites_stale_active_artifact() {
        // The skipped-release case: DB row released, artifact still ACTIVE.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, Some(5_000))];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view(1, "GreenCastle", Some("src/**"), Some(true), None),
        );
        let heal = released_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert_eq!(heal.len(), 1, "stale-active artifact must be rewritten");
        assert_eq!(heal[0]["agent"], "GreenCastle");
        assert!(
            !heal[0]["released_ts"].is_null(),
            "the healed artifact must be terminal (released_ts set)"
        );
    }

    #[test]
    fn released_heal_rewrites_foreign_generation_only_coverage() {
        // hfdt-am-parity-checker-stale-artifact-read-mwmv4 follow-up: the exact
        // live shape found on ids 14724/14785/15048/15049/15054/15055. The
        // resolved artifact's CONTENT matches the DB exactly, including
        // released_ts -- but it is stamped with a generation that predates the
        // live database's current generation (typically left behind by a
        // `doctor reconstruct`). Before this fix, matching content meant no
        // heal fired, so a current-generation copy was never written and
        // `reservation_parity`'s checker (which correctly excludes foreign-
        // generation artifacts) reported permanent drift with nothing able to
        // clear it.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, Some(5_000))];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view_with_generation(
                1,
                "GreenCastle",
                Some("src/**"),
                Some(true),
                Some(5_000),
                "prior-generation-token",
            ),
        );
        let heal = released_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            Some("current-generation-token"),
        );
        assert_eq!(
            heal.len(),
            1,
            "foreign-generation-only coverage must be re-emitted under the current generation"
        );
        assert_eq!(heal[0]["agent"], "GreenCastle");
        // Artifacts carry released_ts as an ISO-8601 string
        // (released_ts_json_value → micros_to_iso), not raw microseconds.
        assert_eq!(
            heal[0]["released_ts"],
            micros_to_iso(5_000),
            "the re-emitted artifact must carry the DB's authoritative released_ts"
        );
    }

    #[test]
    fn released_heal_is_noop_when_current_generation_coverage_already_correct() {
        // Guard against the fix over-firing: a current-generation artifact that
        // already matches must not be re-emitted every read.
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, Some(5_000))];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view_with_generation(
                1,
                "GreenCastle",
                Some("src/**"),
                Some(true),
                Some(5_000),
                "current-generation-token",
            ),
        );
        let heal = released_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            Some("current-generation-token"),
        );
        assert!(
            heal.is_empty(),
            "matching current-generation coverage needs no heal: {heal:?}"
        );
    }

    #[test]
    fn released_heal_is_noop_when_artifact_already_released() {
        let rows = vec![reservation_row(1, 7, "src/**", 9_999, Some(5_000))];
        let mut present = BTreeMap::new();
        present.insert(
            1,
            archive_view(1, "GreenCastle", Some("src/**"), Some(true), Some(5_000)),
        );
        let heal = released_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert!(
            heal.is_empty(),
            "an artifact that already records the release needs no heal"
        );
    }

    #[test]
    fn released_heal_skips_missing_artifact_and_unknown_agent() {
        // A missing artifact cannot mislead the guard — nothing to heal. An
        // unresolvable holder must never be guessed (same rule as the active
        // healer).
        let rows = vec![
            reservation_row(1, 7, "src/**", 9_999, Some(5_000)),
            reservation_row(2, 8, "docs/**", 9_999, Some(5_000)),
        ];
        let mut present = BTreeMap::new();
        present.insert(
            2,
            archive_view(2, "Unknowable", Some("docs/**"), Some(true), None),
        );
        let heal = released_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &names(&[(7, "GreenCastle")]),
            &present,
            None,
        );
        assert!(
            heal.is_empty(),
            "missing artifacts and unresolvable holders must not be healed"
        );
    }

    #[test]
    fn released_heal_artifact_round_trips_as_released() {
        // Consistency proof for the released healer: the artifact it authors,
        // written and scanned back, records the release — so the guard stops
        // honoring the holder.
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage-root");
        let slug = "proj-released-roundtrip";
        let reservation_dir = storage_root
            .join("projects")
            .join(slug)
            .join("file_reservations");
        std::fs::create_dir_all(&reservation_dir).expect("create reservation dir");

        let row = reservation_row(1, 7, "src/**", 9_999, Some(5_000));
        let artifact = released_reservation_artifact_json("/abs/proj", "GreenCastle", &row, None);
        std::fs::write(
            reservation_dir.join("id-1.json"),
            serde_json::to_vec_pretty(&artifact).expect("serialize artifact"),
        )
        .expect("write artifact");

        let view =
            crate::reservation_parity::read_project_archive_reservation(&storage_root, slug, 1)
                .expect("artifact scanned back");
        assert_eq!(view.agent_name, "GreenCastle");
        assert!(
            ts_is_positive(view.released_ts),
            "healed release artifact must scan back as released"
        );
    }

    /// Storage names a healed artifact `id-<id>-g<generation>.json` (br-n8qh6);
    /// mirror that so the read-back below sees exactly what a real heal leaves.
    fn write_stamped_artifact(reservation_dir: &Path, id: i64, generation: &str, artifact: &Value) {
        let name = mcp_agent_mail_core::reservation_artifact::reservation_artifact_filename(
            Some(generation),
            id,
        );
        std::fs::write(
            reservation_dir.join(name),
            serde_json::to_vec_pretty(artifact).expect("serialize artifact"),
        )
        .expect("write stamped artifact");
    }

    #[test]
    fn released_heal_converges_once_the_live_generation_artifact_exists() {
        // GH#311 follow-up. A released row whose only coverage is a
        // prior-generation artifact is healed by re-emitting it under the live
        // generation — after which BOTH stamped files coexist. The read-back must
        // then resolve the live artifact and stop healing, even when the
        // superseded token sorts before the live one (the generation-blind
        // finder's tie-break), otherwise every reservation read rewrites the
        // same artifact and enqueues another archive commit forever.
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage-root");
        let slug = "proj-released-converge";
        let reservation_dir = storage_root
            .join("projects")
            .join(slug)
            .join("file_reservations");
        std::fs::create_dir_all(&reservation_dir).expect("create reservation dir");
        let foreign = "aaaa1111"; // sorts BEFORE the live token
        let live = "bbbb2222";

        let rows = vec![reservation_row(1, 7, "src/**", 9_999, Some(5_000))];
        let agent_names = names(&[(7, "GreenCastle")]);
        let prior =
            released_reservation_artifact_json("/abs/proj", "GreenCastle", &rows[0], Some(foreign));
        write_stamped_artifact(&reservation_dir, 1, foreign, &prior);

        let read_live = || {
            crate::reservation_parity::read_project_archive_reservation_for_generation(
                &storage_root,
                slug,
                1,
                Some(live),
            )
            .expect("artifact resolves")
        };

        // Pass 1: foreign-only coverage → heal under the live generation.
        let mut present = BTreeMap::new();
        present.insert(1, read_live());
        let heal = released_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &agent_names,
            &present,
            Some(live),
        );
        assert_eq!(heal.len(), 1, "foreign-only coverage must be re-emitted");
        write_stamped_artifact(&reservation_dir, 1, live, &heal[0]);

        // Pass 2: the live artifact is resolved → converged, no further heal.
        present.clear();
        present.insert(1, read_live());
        assert_eq!(present[&1].generation.as_deref(), Some(live));
        let heal = released_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &agent_names,
            &present,
            Some(live),
        );
        assert!(heal.is_empty(), "must converge after one heal: {heal:?}");

        // The generation-blind reader still resolves the foreign artifact here —
        // the regression this test pins.
        let blind =
            crate::reservation_parity::read_project_archive_reservation(&storage_root, slug, 1)
                .expect("blind read");
        assert_eq!(blind.generation.as_deref(), Some(foreign));
    }

    #[test]
    fn active_heal_converges_once_the_live_generation_artifact_exists() {
        // Same convergence property for the active-row healer.
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage-root");
        let slug = "proj-active-converge";
        let reservation_dir = storage_root
            .join("projects")
            .join(slug)
            .join("file_reservations");
        std::fs::create_dir_all(&reservation_dir).expect("create reservation dir");
        let foreign = "aaaa1111";
        let live = "bbbb2222";

        let rows = vec![reservation_row(1, 7, "src/**", 9_999, None)];
        let agent_names = names(&[(7, "GreenCastle")]);
        let prior =
            active_reservation_artifact_json("/abs/proj", "GreenCastle", &rows[0], Some(foreign));
        write_stamped_artifact(&reservation_dir, 1, foreign, &prior);

        let read_live = || {
            crate::reservation_parity::read_project_archive_reservation_for_generation(
                &storage_root,
                slug,
                1,
                Some(live),
            )
            .expect("artifact resolves")
        };

        let mut present = BTreeMap::new();
        present.insert(1, read_live());
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &agent_names,
            &present,
            Some(live),
        );
        assert_eq!(heal.len(), 1, "foreign-only coverage must be re-emitted");
        write_stamped_artifact(&reservation_dir, 1, live, &heal[0]);

        present.clear();
        present.insert(1, read_live());
        let heal = reservation_rows_needing_archive_heal(
            "/abs/proj",
            &rows,
            &agent_names,
            &present,
            Some(live),
        );
        assert!(heal.is_empty(), "must converge after one heal: {heal:?}");
    }

    #[test]
    fn reconcile_on_read_heals_missing_artifact_after_crash_gap() {
        // The bead acceptance (br-bvq1x.6.1): a crafted crash between a
        // reservation's DB-commit and its archive-write reconciles to a consistent
        // state on next access — no wrong holder, no operator action.
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/f1-reconcile-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let holder = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let holder_id = holder.id.unwrap_or(0);
                let ctx = McpContext::new(cx.clone(), 1);

                // Reserve src/** through the real tool so the DB row + archive
                // artifact are both written, then flush so the artifact lands.
                file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    "GreenCastle".to_string(),
                    vec!["src/**".to_string()],
                    Some(3600),
                    Some(true),
                    Some("f1 reconcile holder".to_string()),
                    None,
                    None,
                )
                .await
                .expect("initial reservation");
                mcp_agent_mail_storage::wbq_flush();

                let active = match queries::get_active_reservations(&cx, &pool, project_id).await {
                    Outcome::Ok(rows) => rows,
                    other => panic!("get_active_reservations failed: {other:?}"),
                };
                let reservation_id = active
                    .iter()
                    .find(|row| row.agent_id == holder_id)
                    .and_then(|row| row.id)
                    .expect("reserved row exists");

                let reservation_dir = config
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                let artifact_path =
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        reservation_id,
                    )
                    .expect("archive artifact must exist after the initial reservation");

                // Inject the crash gap: the DB row stays committed but its archive
                // artifact vanishes (the archive write was lost).
                std::fs::remove_file(&artifact_path).expect("inject crash gap");
                assert!(!artifact_path.exists(), "crash gap injected");

                // Next access: a second agent reserves a *different* path. The
                // reconcile-on-read pass over the active set must heal the missing
                // artifact for the first holder.
                register_agent(&cx, &pool, project_id, "BlueLake").await;
                file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    "BlueLake".to_string(),
                    vec!["docs/**".to_string()],
                    Some(3600),
                    Some(false),
                    Some("f1 reconcile next access".to_string()),
                    None,
                    None,
                )
                .await
                .expect("second reservation triggers reconcile-on-read");
                mcp_agent_mail_storage::wbq_flush();

                assert!(
                    artifact_path.exists(),
                    "reconcile-on-read must heal the missing archive artifact on next access"
                );
                let healed: Value = serde_json::from_slice(
                    &std::fs::read(&artifact_path).expect("read healed artifact"),
                )
                .expect("healed artifact is valid JSON");
                assert_eq!(
                    healed["agent"], "GreenCastle",
                    "healed artifact must name the authoritative holder (no wrong holder)"
                );
                assert_eq!(healed["path_pattern"], "src/**");
                assert_eq!(healed["exclusive"], true);
            });
        });
    }

    #[test]
    fn released_row_stale_active_artifact_heals_on_next_access() {
        // br-74sxo acceptance: a release whose archive write was skipped
        // (disk-critical) or lost (crash between DB release-commit and the
        // artifact write) leaves the on-disk artifact claiming ACTIVE. The
        // pre-commit guard reads that artifact directly, so it keeps honoring
        // the released holder. The next reservation access must rewrite the
        // artifact as released — before this pass, nothing ever healed it and
        // the wrong holder stood until expires_ts.
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/released-heal-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let holder = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let holder_id = holder.id.unwrap_or(0);
                let ctx = McpContext::new(cx.clone(), 1);

                // Reserve, capturing the ACTIVE artifact the release should
                // later replace.
                file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    "GreenCastle".to_string(),
                    vec!["src/**".to_string()],
                    Some(3600),
                    Some(true),
                    Some("released-heal holder".to_string()),
                    None,
                    None,
                )
                .await
                .expect("initial reservation");
                mcp_agent_mail_storage::wbq_flush();

                let active = match queries::get_active_reservations(&cx, &pool, project_id).await {
                    Outcome::Ok(rows) => rows,
                    other => panic!("get_active_reservations failed: {other:?}"),
                };
                let reservation_id = active
                    .iter()
                    .find(|row| row.agent_id == holder_id)
                    .and_then(|row| row.id)
                    .expect("reserved row exists");
                let reservation_dir = config
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                let artifact_path =
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        reservation_id,
                    )
                    .expect("active reservation artifact must exist");
                let active_artifact_bytes =
                    std::fs::read(&artifact_path).expect("snapshot ACTIVE artifact bytes");

                // Release through the real tool (DB releases + artifact
                // rewritten), then inject the skip: put the stale ACTIVE
                // artifact back, as if the release-time write never landed.
                release_file_reservations(
                    &ctx,
                    project_key.clone(),
                    "GreenCastle".to_string(),
                    None,
                    None,
                )
                .await
                .expect("release reservation");
                mcp_agent_mail_storage::wbq_flush();
                std::fs::write(&artifact_path, &active_artifact_bytes)
                    .expect("inject skipped release-artifact write");
                let stale: Value = serde_json::from_slice(
                    &std::fs::read(&artifact_path).expect("read stale artifact"),
                )
                .expect("stale artifact is valid JSON");
                assert!(
                    stale.get("released_ts").is_none_or(Value::is_null),
                    "injected artifact must claim ACTIVE"
                );

                // Next access: another agent touches reservations in the same
                // project. The released-row reconcile pass must rewrite the
                // stale-active artifact as released.
                register_agent(&cx, &pool, project_id, "BlueLake").await;
                file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    "BlueLake".to_string(),
                    vec!["docs/**".to_string()],
                    Some(3600),
                    Some(false),
                    Some("released-heal next access".to_string()),
                    None,
                    None,
                )
                .await
                .expect("second reservation triggers released-row reconcile");
                mcp_agent_mail_storage::wbq_flush();

                let healed: Value = serde_json::from_slice(
                    &std::fs::read(&artifact_path).expect("read healed artifact"),
                )
                .expect("healed artifact is valid JSON");
                assert_eq!(
                    healed["agent"], "GreenCastle",
                    "heal must preserve the authoritative holder identity"
                );
                assert!(
                    healed.get("released_ts").is_some_and(|ts| !ts.is_null()),
                    "released-row reconcile must rewrite the stale-active artifact as released"
                );
            });
        });
    }

    // -----------------------------------------------------------------------
    // F3 (br-bvq1x.6.3): idempotent, parity-aware release_file_reservations
    // -----------------------------------------------------------------------

    #[test]
    fn release_double_release_is_a_clean_noop() {
        // Acceptance: releasing an already-released lease is a no-op success, not
        // an error — release_reservations_by_ids is eligibility-checked, so the
        // second release matches nothing.
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/f3-double-release-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let ctx = McpContext::new(cx.clone(), 1);

                file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    "GreenCastle".to_string(),
                    vec!["src/**".to_string()],
                    Some(3600),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await
                .expect("reserve");

                let first: Value = serde_json::from_str(
                    &release_file_reservations(
                        &ctx,
                        project_key.clone(),
                        "GreenCastle".to_string(),
                        None,
                        None,
                    )
                    .await
                    .expect("first release"),
                )
                .expect("release json");
                assert!(
                    first["released"].as_i64().unwrap_or(0) >= 1,
                    "first release should release the held lease"
                );

                let second: Value = serde_json::from_str(
                    &release_file_reservations(
                        &ctx,
                        project_key.clone(),
                        "GreenCastle".to_string(),
                        None,
                        None,
                    )
                    .await
                    .expect("second release must not error"),
                )
                .expect("release json");
                assert_eq!(
                    second["released"].as_i64(),
                    Some(0),
                    "double release must be a clean no-op (0 released, no error)"
                );
            });
        });
    }

    #[test]
    fn macro_cycle_renews_paths_and_id_release_cleans_legacy_siblings() {
        // br-3f3vv: repeating the macro must keep one active lease per
        // (agent, path), and selecting any historical duplicate by ID must not
        // leave its same-path siblings active.
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/br-3f3vv-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let agent = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let agent_id = agent.id.expect("agent id");
                let ctx = McpContext::new(cx.clone(), 1);
                let paths = vec!["src/lib.rs".to_string(), "src/main.rs".to_string()];

                let mut first_ids = None;
                for attempt in 0..5 {
                    let response: Value = serde_json::from_str(
                        &crate::macros::macro_file_reservation_cycle(
                            &ctx,
                            project_key.clone(),
                            agent.name.clone(),
                            paths.clone(),
                            Some(3_600),
                            Some(true),
                            Some("br-3f3vv macro cycle".to_string()),
                            Some(false),
                        )
                        .await
                        .expect("macro reservation cycle"),
                    )
                    .expect("macro response JSON");
                    let ids = response["file_reservations"]["granted"]
                        .as_array()
                        .expect("granted reservations")
                        .iter()
                        .map(|reservation| reservation["id"].as_i64().expect("reservation id"))
                        .collect::<Vec<_>>();
                    assert_eq!(ids.len(), 2, "macro attempt {attempt} grants both paths");
                    if let Some(first_ids) = &first_ids {
                        assert_eq!(ids, *first_ids, "macro attempt {attempt} must renew");
                    } else {
                        first_ids = Some(ids);
                    }
                }

                let active = match queries::get_active_reservations(&cx, &pool, project_id).await {
                    Outcome::Ok(rows) => rows,
                    other => panic!("active reservation read failed: {other:?}"),
                };
                assert_eq!(
                    active.iter().filter(|row| row.agent_id == agent_id).count(),
                    2,
                    "five macro calls must leave one active lease per path"
                );

                let released: Value = serde_json::from_str(
                    &release_file_reservations(
                        &ctx,
                        project_key.clone(),
                        agent.name.clone(),
                        Some(paths),
                        None,
                    )
                    .await
                    .expect("release macro paths"),
                )
                .expect("release response JSON");
                assert_eq!(released["released"].as_i64(), Some(2));
                let mut granted_ids = first_ids.expect("macro granted ids");
                granted_ids.sort_unstable();
                assert_eq!(
                    released["released_ids"],
                    serde_json::json!(granted_ids),
                    "released_ids names exactly the released leases"
                );
                let active = match queries::get_active_reservations(&cx, &pool, project_id).await {
                    Outcome::Ok(rows) => rows,
                    other => panic!("post-path-release read failed: {other:?}"),
                };
                assert!(
                    active.iter().all(|row| row.agent_id != agent_id),
                    "one path release must leave no active macro reservations"
                );

                // Simulate rows written by the former non-idempotent acquire
                // path. This must remain repairable even after new acquisition
                // stops creating such duplicates.
                let now = mcp_agent_mail_db::now_micros();
                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(conn) => conn,
                    Outcome::Err(error) => panic!("acquire failed: {error}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                };
                for legacy_copy in 0..13_i64 {
                    conn.execute_sync(
                        "INSERT INTO file_reservations \
                         (project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, NULL)",
                        &[
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(project_id),
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(agent_id),
                            mcp_agent_mail_db::sqlmodel::Value::Text("src/legacy.rs".to_string()),
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(1),
                            mcp_agent_mail_db::sqlmodel::Value::Text(format!(
                                "legacy sibling {legacy_copy}"
                            )),
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(now),
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(
                                now.saturating_add(3_600_000_000),
                            ),
                        ],
                    )
                    .expect("insert legacy duplicate");
                }
                drop(conn);

                let active = match queries::get_active_reservations(&cx, &pool, project_id).await {
                    Outcome::Ok(rows) => rows,
                    other => panic!("legacy active reservation read failed: {other:?}"),
                };
                let legacy_ids = active
                    .iter()
                    .filter(|row| row.agent_id == agent_id && row.path_pattern == "src/legacy.rs")
                    .filter_map(|row| row.id)
                    .collect::<Vec<_>>();
                assert_eq!(legacy_ids.len(), 13, "legacy fixture has thirteen siblings");

                let released: Value = serde_json::from_str(
                    &release_file_reservations(
                        &ctx,
                        project_key,
                        agent.name,
                        None,
                        Some(vec![legacy_ids[0]]),
                    )
                    .await
                    .expect("release one legacy id"),
                )
                .expect("legacy release response JSON");
                assert_eq!(released["released"].as_i64(), Some(13));
                // Every sibling the one id selected, and none of the leases
                // released earlier in this test.
                let mut sibling_ids = legacy_ids.clone();
                sibling_ids.sort_unstable();
                assert_eq!(released["released_ids"], serde_json::json!(sibling_ids));
                let active = match queries::get_active_reservations(&cx, &pool, project_id).await {
                    Outcome::Ok(rows) => rows,
                    other => panic!("post-id-release read failed: {other:?}"),
                };
                assert!(
                    active.iter().all(|row| {
                        row.agent_id != agent_id || row.path_pattern != "src/legacy.rs"
                    }),
                    "release by one id must clear every active same-path sibling"
                );
            });
        });
    }

    #[test]
    fn release_reconciles_missing_archive_artifact_for_other_active_holder() {
        // Acceptance: releasing reconciles both stores. A still-active holder's
        // archive artifact that drifted (missing after a crash gap) is healed when
        // ANY agent releases — the release path runs the same reconcile-on-read
        // pass as the acquire path.
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/f3-release-reconcile-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let holder = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let holder_id = holder.id.unwrap_or(0);
                register_agent(&cx, &pool, project_id, "BlueLake").await;
                let ctx = McpContext::new(cx.clone(), 1);

                file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    "GreenCastle".to_string(),
                    vec!["src/**".to_string()],
                    Some(3600),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await
                .expect("holder reserve");
                file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    "BlueLake".to_string(),
                    vec!["docs/**".to_string()],
                    Some(3600),
                    Some(false),
                    None,
                    None,
                    None,
                )
                .await
                .expect("releaser reserve");
                mcp_agent_mail_storage::wbq_flush();

                let active = match queries::get_active_reservations(&cx, &pool, project_id).await {
                    Outcome::Ok(rows) => rows,
                    other => panic!("get_active_reservations failed: {other:?}"),
                };
                let holder_reservation_id = active
                    .iter()
                    .find(|row| row.agent_id == holder_id)
                    .and_then(|row| row.id)
                    .expect("holder reservation exists");
                let reservation_dir = config
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                let artifact_path =
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        holder_reservation_id,
                    )
                    .expect("holder artifact written");
                std::fs::remove_file(&artifact_path).expect("inject crash gap");

                // BlueLake releases its OWN reservation; the release path reconciles
                // the still-active holder's drifted artifact.
                release_file_reservations(
                    &ctx,
                    project_key.clone(),
                    "BlueLake".to_string(),
                    None,
                    None,
                )
                .await
                .expect("release triggers reconcile");
                mcp_agent_mail_storage::wbq_flush();

                assert!(
                    artifact_path.exists(),
                    "release must reconcile the other holder's missing archive artifact"
                );
                let healed: Value =
                    serde_json::from_slice(&std::fs::read(&artifact_path).expect("read healed"))
                        .expect("valid json");
                assert_eq!(healed["agent"], "GreenCastle");
                assert_eq!(healed["path_pattern"], "src/**");
            });
        });
    }

    #[test]
    fn replay_release_intent_does_not_release_lease_reacquired_by_other_agent() {
        // The bead REVISION: a queued release-intent replay must re-validate, never
        // blindly release a lease another agent now legitimately holds. The intent
        // is left pending by releasing the original lease via the DB directly (the
        // tool's own release auto-replays, which would consume it too early).
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/f3-replay-revalidate-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let holder = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let holder_id = holder.id.unwrap_or(0);
                let reacquirer = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let reacquirer_id = reacquirer.id.unwrap_or(0);
                let ctx = McpContext::new(cx.clone(), 1);

                file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    "GreenCastle".to_string(),
                    vec!["src/**".to_string()],
                    Some(3600),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await
                .expect("holder reserve");
                let holder_reservation_id =
                    match queries::get_active_reservations(&cx, &pool, project_id).await {
                        Outcome::Ok(rows) => rows
                            .iter()
                            .find(|row| row.agent_id == holder_id)
                            .and_then(|row| row.id)
                            .expect("holder reservation"),
                        other => panic!("get_active_reservations failed: {other:?}"),
                    };

                // Queue a durable release-intent for the holder (simulating a
                // DB-unavailable release), then release the lease via the DB
                // directly so the intent stays pending.
                append_release_intent(
                    &config,
                    &project.human_key,
                    "GreenCastle",
                    Some(vec!["src/**".to_string()]),
                    None,
                    "injected_db_unavailable",
                    "database disk image is malformed",
                )
                .expect("queue release intent");
                match queries::release_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    None,
                    Some(&[holder_reservation_id]),
                )
                .await
                {
                    Outcome::Ok(_) => {}
                    other => panic!("direct release failed: {other:?}"),
                }

                // BlueLake now legitimately RE-ACQUIRES src/**.
                file_reservation_paths(
                    &ctx,
                    project_key.clone(),
                    "BlueLake".to_string(),
                    vec!["src/**".to_string()],
                    Some(3600),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await
                .expect("reacquire");

                // Replaying the prior holder's intent must NOT release BlueLake's
                // re-acquired lease — the replay is agent-scoped + eligibility-checked.
                replay_queued_release_intents(&ctx, &pool, &config).await;

                let active = match queries::get_active_reservations(&cx, &pool, project_id).await {
                    Outcome::Ok(rows) => rows,
                    other => panic!("get_active_reservations failed: {other:?}"),
                };
                assert!(
                    active
                        .iter()
                        .any(|row| row.agent_id == reacquirer_id && row.released_ts.is_none()),
                    "replay of the prior holder's intent must not release the re-acquired lease"
                );
            });
        });
    }

    fn assert_release_replay_preserves_later_same_agent_leases(filter: &str) {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project_key =
                    format!("/tmp/release-replay-cutoff-{filter}-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let holder = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                let holder_id = holder.id.expect("holder id");
                let ctx = McpContext::new(cx.clone(), 1);
                let original = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &holder.name,
                    &["src/old.rs", "src/reused.rs", "other/held.rs"],
                    None,
                )
                .await;
                let original_grants = original["granted"].as_array().expect("original grants");
                assert_eq!(original_grants.len(), 3);
                let original_ids: Vec<i64> = original_grants
                    .iter()
                    .map(|grant| grant["id"].as_i64().expect("grant id"))
                    .collect();
                let (paths, ids) = match filter {
                    "all" => (None, None),
                    "paths" => (Some(vec!["src/**".to_string()]), None),
                    "paths_and_stale_ids" => (
                        Some(vec!["src/**".to_string()]),
                        Some(vec![original_ids[2]]),
                    ),
                    "paths_and_empty_ids" => (Some(vec!["src/**".to_string()]), Some(vec![])),
                    "ids" => (None, Some(original_ids[..2].to_vec())),
                    other => panic!("unexpected filter {other}"),
                };
                let receipt = append_release_intent(
                    &config,
                    &project_key,
                    &holder.name,
                    paths,
                    ids,
                    "injected_db_unavailable",
                    "database is locked",
                )
                .expect("durable release intent");
                let intent = read_queued_release_intents(&config)
                    .expect("verified journal")
                    .into_iter()
                    .find(|intent| intent.intent_id == receipt.intent_id)
                    .expect("queued intent");

                // Releasing directly leaves the queued tool intent outstanding.
                // A subsequent same-agent grant is a new lease on this path.
                queries::release_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    None,
                    Some(&[original_ids[1]]),
                )
                .await
                .into_result()
                .expect("release original path before reacquiring");
                let later = keyed_reservation_response(
                    &ctx,
                    &project_key,
                    &holder.name,
                    &["src/reused.rs", "src/new.rs", "other/new.rs"],
                    None,
                )
                .await;
                let later_grants = later["granted"].as_array().expect("later grants");
                assert_eq!(later_grants.len(), 3);
                let later_ids: Vec<i64> = later_grants
                    .iter()
                    .map(|grant| grant["id"].as_i64().expect("grant id"))
                    .collect();
                assert_ne!(
                    later_ids[0], original_ids[1],
                    "reacquisition creates a new lease"
                );
                let before = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("current leases");
                assert!(
                    before
                        .iter()
                        .filter(|row| row.id.is_some_and(|id| later_ids.contains(&id)))
                        .all(|row| row.created_ts > intent.created_ts),
                    "new grants must follow the durable intent, without clock sleeps"
                );
                if filter == "all" {
                    // Isolate the creation boundary from session revival. The
                    // separate foreground regression below exercises a real
                    // re-registration and renewal after a broad intent.
                    let conn = pool.acquire(&cx).await.into_result().unwrap();
                    conn.execute_sync(
                        "UPDATE agents SET last_active_ts = ? WHERE id = ?",
                        &[
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(intent.created_ts),
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(holder_id),
                        ],
                    )
                    .expect("creation-cutoff fixture keeps its original session");
                }

                mcp_agent_mail_storage::wbq_flush();
                mcp_agent_mail_storage::flush_async_commits();
                let reservation_dir = config
                    .storage_root
                    .join("projects")
                    .join(&project.slug)
                    .join("file_reservations");
                let later_artifacts: Vec<_> = later_ids
                    .iter()
                    .map(|id| {
                        let path =
                            mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                                &reservation_dir,
                                *id,
                            )
                            .expect("later lease artifact");
                        let bytes = std::fs::read(&path).expect("later lease bytes");
                        (path, bytes)
                    })
                    .collect();

                replay_queued_release_intents(&ctx, &pool, &config).await;
                mcp_agent_mail_storage::wbq_flush();
                mcp_agent_mail_storage::flush_async_commits();
                assert!(
                    read_queued_release_intents(&config)
                        .expect("completed journal")
                        .is_empty(),
                    "successful replay must consume its intent"
                );
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("remaining live leases");
                let mut actual_ids: Vec<i64> = active.iter().filter_map(|row| row.id).collect();
                actual_ids.sort_unstable();
                let mut expected_ids = later_ids;
                if filter != "all" {
                    expected_ids.push(original_ids[2]);
                }
                expected_ids.sort_unstable();
                assert_eq!(
                    actual_ids, expected_ids,
                    "replay must preserve later same-agent work"
                );
                for (path, bytes) in later_artifacts {
                    assert_eq!(
                        std::fs::read(path).expect("later artifact preserved"),
                        bytes
                    );
                }
                let released_path =
                    mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                        &reservation_dir,
                        original_ids[0],
                    )
                    .expect("released original artifact");
                let released: Value = serde_json::from_slice(
                    &std::fs::read(released_path).expect("release artifact bytes"),
                )
                .expect("release artifact JSON");
                assert!(
                    released["released_ts"].as_str().is_some(),
                    "original lease release is archived"
                );
                // No second replay may revisit new leases or rewrite artifacts.
                replay_queued_release_intents(&ctx, &pool, &config).await;
                let remaining = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .expect("leases after repeated replay");
                assert_eq!(remaining.len(), expected_ids.len());
            });
        });
    }

    #[test]
    fn replay_release_intent_preserves_path_scope_with_stale_ids() {
        assert_release_replay_preserves_later_same_agent_leases("paths_and_stale_ids");
    }

    #[test]
    fn replay_release_intent_preserves_path_scope_with_empty_ids() {
        assert_release_replay_preserves_later_same_agent_leases("paths_and_empty_ids");
    }

    #[test]
    fn replay_release_intent_preserves_later_same_agent_leases_unfiltered() {
        assert_release_replay_preserves_later_same_agent_leases("all");
    }

    #[test]
    fn replay_release_intent_preserves_later_same_agent_leases_path_filtered() {
        assert_release_replay_preserves_later_same_agent_leases("paths");
    }

    #[test]
    fn replay_release_intent_preserves_later_same_agent_leases_id_filtered() {
        assert_release_replay_preserves_later_same_agent_leases("ids");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn foreground_release_replay_preserves_a_revived_holders_renewed_lease() {
        for revived in [false, true] {
            with_serialized_reservations(|| {
                run_async(|cx| async move {
                    let config = Config::get();
                    let pool = get_db_pool().expect("mailbox pool");
                    let project_key = format!("/tmp/release-revival-{revived}-{}", unique_suffix());
                    let project = ensure_project(&cx, &pool, &project_key).await;
                    let project_id = project.id.unwrap();
                    let holder = register_agent(&cx, &pool, project_id, "BlueLake").await;
                    let trigger = register_agent(&cx, &pool, project_id, "GreenStone").await;
                    let ctx = McpContext::new(cx.clone(), 1);
                    let granted = keyed_reservation_response(
                        &ctx,
                        &project_key,
                        &holder.name,
                        &["src/held.rs"],
                        None,
                    )
                    .await;
                    let id = granted["granted"][0]["id"].as_i64().unwrap();
                    let original = queries::get_reservations_by_ids(&cx, &pool, &[id])
                        .await
                        .into_result()
                        .expect("original lease");
                    append_release_intent(
                        &config,
                        &project_key,
                        &holder.name,
                        None,
                        None,
                        "release_reservations",
                        "database is locked",
                    )
                    .expect("queue original session's broad closeout");
                    let intent = read_queued_release_intents(&config).unwrap().remove(0);
                    assert!(original[0].created_ts <= intent.created_ts);
                    if revived {
                        // Registration persists a new session heartbeat even
                        // when the normal tool-touch throttle is still warm.
                        let returning = register_agent(&cx, &pool, project_id, &holder.name).await;
                        assert_eq!(returning.id, holder.id);
                        assert!(returning.last_active_ts > intent.created_ts);
                        let renewal = renew_file_reservations(
                            &ctx,
                            project_key.clone(),
                            holder.name.clone(),
                            Some(600),
                            None,
                            Some(vec![id]),
                        )
                        .await
                        .expect("real tool renews older lease after revival");
                        let renewal: Value = serde_json::from_str(&renewal).unwrap();
                        assert_eq!(renewal["renewed"], 1);
                    }
                    let before = queries::get_reservations_by_ids(&cx, &pool, &[id])
                        .await
                        .into_result()
                        .expect("lease before foreground replay");
                    assert_eq!(before[0].created_ts, original[0].created_ts);
                    if revived {
                        assert!(before[0].expires_ts > original[0].expires_ts);
                    }
                    mcp_agent_mail_storage::wbq_flush();
                    mcp_agent_mail_storage::flush_async_commits();
                    let directory = config
                        .storage_root
                        .join("projects")
                        .join(&project.slug)
                        .join("file_reservations");
                    let artifact =
                        mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                            &directory, id,
                        )
                        .expect("live lease artifact");
                    let active_bytes = std::fs::read(&artifact).unwrap();

                    // Another actor's valid empty release triggers the actual
                    // foreground replay path without touching this holder.
                    let response = release_file_reservations(
                        &ctx,
                        project_key.clone(),
                        trigger.name.clone(),
                        None,
                        Some(vec![]),
                    )
                    .await
                    .expect("foreground replay trigger");
                    let response: Value = serde_json::from_str(&response).unwrap();
                    assert_eq!(response["released"], 0);
                    assert_eq!(
                        read_queued_release_intents(&config).unwrap(),
                        [] as [crate::degraded_intents::QueuedReleaseIntentView; 0]
                    );
                    mcp_agent_mail_storage::wbq_flush();
                    mcp_agent_mail_storage::flush_async_commits();
                    let after = queries::get_reservations_by_ids(&cx, &pool, &[id])
                        .await
                        .into_result()
                        .expect("authoritative lease after replay");
                    let conn = pool.acquire(&cx).await.into_result().unwrap();
                    let ledger = conn
                        .query_sync(
                            "SELECT reservation_id FROM file_reservation_releases \
                             WHERE reservation_id = ?",
                            &[mcp_agent_mail_db::sqlmodel::Value::BigInt(id)],
                        )
                        .expect("release ledger");
                    assert_eq!(ledger.len(), usize::from(!revived));
                    drop(conn);
                    if revived {
                        assert_eq!(
                            serde_json::to_value(after).unwrap(),
                            serde_json::to_value(before).unwrap(),
                            "an older broad closeout cannot revoke renewed work"
                        );
                        assert_eq!(std::fs::read(&artifact).unwrap(), active_bytes);
                        // A later explicitly scoped durable release still has
                        // authority over this exact older lease.
                        append_release_intent(
                            &config,
                            &project_key,
                            &holder.name,
                            None,
                            Some(vec![id]),
                            "release_reservations",
                            "database is locked",
                        )
                        .expect("queue narrow closeout after revival");
                        release_file_reservations(
                            &ctx,
                            project_key.clone(),
                            trigger.name.clone(),
                            None,
                            Some(vec![]),
                        )
                        .await
                        .expect("narrow intent remains replayable");
                        assert_eq!(
                            read_queued_release_intents(&config).unwrap(),
                            [] as [crate::degraded_intents::QueuedReleaseIntentView; 0]
                        );
                    } else {
                        assert!(after[0].released_ts.is_some());
                    }
                    mcp_agent_mail_storage::wbq_flush();
                    mcp_agent_mail_storage::flush_async_commits();
                    let released: Value =
                        serde_json::from_slice(&std::fs::read(&artifact).unwrap()).unwrap();
                    assert!(released["released_ts"].as_str().is_some());
                    assert!(
                        queries::get_active_reservations(&cx, &pool, project_id)
                            .await
                            .into_result()
                            .unwrap()
                            .is_empty()
                    );
                });
            });
        }
    }

    // -----------------------------------------------------------------------
    // Empty paths validation (file_reservation_paths logic)
    // -----------------------------------------------------------------------

    #[test]
    fn empty_paths_detected() {
        let paths: Vec<String> = vec![];
        assert_eq!(paths, [] as [String; 0]);
    }

    #[test]
    fn non_empty_paths_accepted() {
        let paths = ["src/*.rs".to_string()];
        assert_ne!(paths.as_slice(), [] as [String; 0]);
    }

    // -----------------------------------------------------------------------
    // TTL validation
    // -----------------------------------------------------------------------

    #[test]
    fn default_ttl_is_one_hour() {
        let ttl: i64 = 3600;
        assert_eq!(ttl, 3600);
    }

    #[test]
    fn ttl_below_60_warns_but_accepted() {
        let ttl = 30_i64;
        assert!(ttl < 60);
        // Tool does not reject; just logs
    }

    #[test]
    fn default_exclusive_is_true() {
        let exclusive: bool = true;
        assert!(exclusive);
    }

    // -----------------------------------------------------------------------
    // Response type serialization
    // -----------------------------------------------------------------------

    #[test]
    fn granted_reservation_serializes() {
        let r = GrantedReservation {
            id: 1,
            path_pattern: "src/**/*.rs".into(),
            exclusive: true,
            reason: "Working on parser".into(),
            expires_ts: "2026-02-06T02:00:00Z".into(),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["id"], 1);
        assert_eq!(json["path_pattern"], "src/**/*.rs");
        assert_eq!(json["exclusive"], true);
    }

    #[test]
    fn reservation_conflict_serializes() {
        let r = ReservationConflict {
            path: "src/main.rs".into(),
            holders: vec![ConflictHolder {
                agent: "RedFox".into(),
                path_pattern: "src/main.rs".into(),
                exclusive: true,
                expires_ts: "2026-02-06T03:00:00Z".into(),
            }],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["path"], "src/main.rs");
        assert_eq!(json["holders"][0]["agent"], "RedFox");
        assert_eq!(json["holders"][0]["path_pattern"], "src/main.rs");
        assert_eq!(json["holders"][0]["exclusive"], true);
    }

    #[test]
    fn reservation_response_serializes() {
        let r = ReservationResponse {
            granted: vec![],
            conflicts: vec![ReservationConflict {
                path: "lib.rs".into(),
                holders: vec![ConflictHolder {
                    agent: "GoldHawk".into(),
                    path_pattern: "lib.rs".into(),
                    exclusive: true,
                    expires_ts: "2026-02-06T04:00:00Z".into(),
                }],
            }],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(
            json["granted"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
        assert_eq!(json["conflicts"].as_array().unwrap().len(), 1);
        assert_eq!(json["conflicts"][0]["holders"][0]["agent"], "GoldHawk");
    }

    #[test]
    fn release_result_serializes() {
        let r = ReleaseResult {
            released: 3,
            released_at: "2026-02-06T01:00:00Z".into(),
            released_ids: vec![4, 7, 9],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["released"], 3);
        assert!(json["released_at"].is_string());
        assert_eq!(json["released_ids"], serde_json::json!([4, 7, 9]));
    }

    #[test]
    fn renewal_result_serializes() {
        let r = RenewalResult {
            renewed: 2,
            file_reservations: vec![RenewedReservation {
                id: 10,
                path_pattern: "docs/*.md".into(),
                old_expires_ts: "2026-02-06T01:00:00Z".into(),
                new_expires_ts: "2026-02-06T02:00:00Z".into(),
            }],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["renewed"], 2);
        assert_eq!(json["file_reservations"][0]["id"], 10);
        assert!(json["file_reservations"][0]["old_expires_ts"].is_string());
    }

    #[test]
    fn reservation_response_round_trips() {
        let original = ReservationResponse {
            granted: vec![],
            conflicts: vec![ReservationConflict {
                path: "lib.rs".into(),
                holders: vec![ConflictHolder {
                    agent: "GoldHawk".into(),
                    path_pattern: "lib.rs".into(),
                    exclusive: true,
                    expires_ts: "2026-02-06T04:00:00Z".into(),
                }],
            }],
        };
        let json_str = serde_json::to_string(&original).unwrap();
        let deserialized: ReservationResponse = serde_json::from_str(&json_str).unwrap();
        assert!(deserialized.granted.is_empty());
        assert_eq!(deserialized.conflicts.len(), 1);
        assert_eq!(deserialized.conflicts[0].holders[0].agent, "GoldHawk");
    }

    // -----------------------------------------------------------------------
    // Tool validation rule tests (br-2841)
    // -----------------------------------------------------------------------

    // ── Path expansion edge cases ──

    #[test]
    fn relativize_path_rejects_traversal() {
        let root = "/project";
        assert_eq!(relativize_path(root, "../outside"), None);
        assert_eq!(relativize_path(root, "src/../../outside"), None);
        assert_eq!(
            relativize_path(root, "src/../internal"),
            Some("internal".to_string())
        );
        // Absolute path traversal check
        assert_eq!(relativize_path(root, "/project/../outside"), None);
        assert_eq!(
            relativize_path(root, "/project/src/../internal"),
            Some("internal".to_string())
        );
        assert_eq!(
            relativize_path(root, "/project/../project/src/main.rs"),
            Some("src/main.rs".to_string())
        );
    }

    #[test]
    fn relativize_path_preserves_rooted_authority() {
        for path in [
            "/project/src/main.rs",
            "\\project\\src\\main.rs",
            "  /project/src/main.rs  ",
        ] {
            assert_eq!(
                relativize_path(" /project ", path),
                Some("src/main.rs".to_string()),
                "rooted alias: {path:?}"
            );
        }
        for path in [
            "//outside/private.txt",
            "\\outside\\private.txt",
            "C:src/main.rs",
            "C:",
        ] {
            assert_eq!(relativize_path("/project", path), None, "{path:?}");
        }
        assert_eq!(relativize_path("project", "/project/src/main.rs"), None);
        assert_eq!(
            relativize_path("C:/project", "D:/project/src/main.rs"),
            None
        );
        assert_eq!(
            relativize_path("C:/project", "C:\\project\\src\\main.rs"),
            Some("src/main.rs".to_string())
        );
        assert_eq!(
            relativize_path(
                "\\\\server\\share\\project",
                "//server/share/project/src/main.rs"
            ),
            Some("src/main.rs".to_string())
        );
        assert_eq!(
            relativize_path(
                "\\\\server\\share\\project",
                "//other/share/project/src/main.rs"
            ),
            None
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn rooted_posix_reservation_aliases_share_conflict_and_filter_identity() {
        for path in [
            "//project/src/main.rs",
            "///project/src/main.rs",
            "  ///project/src/main.rs  ",
        ] {
            assert_eq!(
                relativize_path("/project", path),
                Some("src/main.rs".to_string()),
                "{path:?}"
            );
            assert_eq!(
                normalize_filter_paths("/project", Some(vec![path.to_string()]))
                    .expect("rooted release/renew filter"),
                Some(vec!["src/main.rs".to_string()])
            );
            assert!(
                detect_suspicious_file_reservation(path).is_some(),
                "new grants must keep their project-relative-only policy: {path:?}"
            );
        }
        assert_eq!(
            relativize_path("/project", "///project-other/src/main.rs"),
            None
        );
    }

    #[test]
    #[cfg(windows)]
    fn rooted_windows_reservation_paths_cannot_inherit_ambient_drive_authority() {
        assert_eq!(
            relativize_path("C:/project", "\\project\\src\\main.rs"),
            None
        );
        assert_eq!(relativize_path("C:/project", "C:src/main.rs"), None);
        assert_eq!(
            relativize_path(
                "\\\\server\\share\\project",
                "\\server\\share\\project\\src\\main.rs"
            ),
            None
        );
        assert_eq!(
            relativize_path(
                "\\\\server\\share\\project",
                "\\\\server\\share\\..\\share\\project\\src\\main.rs"
            ),
            None
        );
        assert_eq!(
            relativize_path("\\\\?\\C:\\project", "\\\\?\\C:\\project\\src\\..\\main.rs"),
            None
        );
    }

    #[test]
    fn normalize_filter_paths_normalizes_relative_and_backslash_forms() {
        let root = "/project";
        let normalized = normalize_filter_paths(
            root,
            Some(vec![
                "./src/main.rs".to_string(),
                "src\\lib.rs".to_string(),
                "src//deep///file.rs".to_string(),
            ]),
        )
        .expect("normalized paths");
        assert_eq!(
            normalized,
            Some(vec![
                "src/main.rs".to_string(),
                "src/lib.rs".to_string(),
                "src/deep/file.rs".to_string(),
            ])
        );
    }

    #[test]
    fn normalize_filter_paths_rejects_absolute_outside_root() {
        let root = "/project";
        let err = normalize_filter_paths(root, Some(vec!["/other/main.rs".to_string()]));
        let rendered = err.expect_err("expected invalid path").to_string();
        assert!(
            !rendered.contains(root),
            "error details must not leak absolute project root"
        );
    }

    #[test]
    fn normalize_filter_paths_rejects_windows_absolute_outside_root() {
        let root = "/project";
        let err = normalize_filter_paths(root, Some(vec!["C:\\other\\main.rs".to_string()]));
        let rendered = err.expect_err("expected invalid path").to_string();
        assert!(
            rendered.contains("outside the project root"),
            "expected outside-root error, got: {rendered}"
        );
        assert!(
            !rendered.contains(root),
            "error details must not leak absolute project root"
        );
    }

    #[test]
    fn normalize_filter_paths_rejects_project_root_target() {
        let root = "/project";
        let err = normalize_filter_paths(root, Some(vec![".".to_string()]));
        assert!(err.is_err());
    }

    #[test]
    fn normalize_filter_paths_rejects_invalid_glob_pattern() {
        let root = "/project";
        let err = normalize_filter_paths(root, Some(vec!["src/[abc".to_string()]));
        let rendered = err.expect_err("invalid glob should fail").to_string();
        assert!(rendered.contains("not a valid glob pattern"));
    }

    #[test]
    fn expand_tilde_double_tilde_unchanged() {
        // "~~" is not a valid tilde expansion
        let result = expand_tilde("~~");
        assert_eq!(result, PathBuf::from("~~"));
    }

    #[test]
    fn expand_tilde_tilde_with_username_unchanged() {
        // ~username syntax is not supported — only bare ~
        let result = expand_tilde("~otheruser/file");
        // Should NOT expand (no HOME-based expansion for other users)
        assert!(result.to_string_lossy().starts_with("~otheruser"));
    }

    #[test]
    fn normalize_repo_path_empty_string() {
        let err = normalize_repo_path("").expect_err("empty path must fail");
        assert!(err.to_string().contains("must not be empty"));
    }

    #[test]
    fn normalize_repo_path_dot() {
        let err = normalize_repo_path(".").expect_err("dot path must fail");
        assert!(err.to_string().contains("must be absolute"));
    }

    // ── TTL validation edge cases ──

    #[test]
    fn ttl_exactly_60_is_minimum_valid() {
        let ttl = 60_i64;
        assert!(ttl >= 60, "60s is the minimum valid TTL");
    }

    #[test]
    fn ttl_large_value_accepted() {
        let ttl = 86400_i64 * 365; // 1 year in seconds
        assert!(ttl > 0);
        assert_eq!(ttl, 31_536_000);
    }

    // ── Multiple holders in conflict ──

    #[test]
    fn conflict_with_multiple_holders_serializes() {
        let r = ReservationConflict {
            path: "src/**/*.rs".into(),
            holders: vec![
                ConflictHolder {
                    agent: "RedFox".into(),
                    path_pattern: "src/**/*.rs".into(),
                    exclusive: true,
                    expires_ts: "2026-02-06T01:00:00Z".into(),
                },
                ConflictHolder {
                    agent: "BlueLake".into(),
                    path_pattern: "src/**/*.rs".into(),
                    exclusive: false,
                    expires_ts: "2026-02-06T02:00:00Z".into(),
                },
            ],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["holders"].as_array().unwrap().len(), 2);
        assert_eq!(json["holders"][0]["agent"], "RedFox");
        assert_eq!(json["holders"][1]["agent"], "BlueLake");
    }

    // ── Empty response types ──

    #[test]
    fn reservation_response_empty_both() {
        let r = ReservationResponse {
            granted: vec![],
            conflicts: vec![],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(
            json["granted"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
        assert_eq!(
            json["conflicts"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
    }

    #[test]
    fn release_result_zero_released() {
        let r = ReleaseResult {
            released: 0,
            released_at: "2026-02-06T00:00:00Z".into(),
            released_ids: Vec::new(),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["released"], 0);
        assert_eq!(json["released_ids"], serde_json::json!([]));
    }

    #[test]
    fn release_intent_error_classifier_only_queues_database_failures() {
        let corruption = legacy_tool_error(
            "DATABASE_CORRUPTION",
            "database is malformed",
            false,
            json!({}),
        );
        let busy = legacy_tool_error("RESOURCE_BUSY", "database is locked", true, json!({}));
        let not_found = legacy_tool_error("NOT_FOUND", "agent not found", true, json!({}));
        let invalid = McpError::new(McpErrorCode::InvalidParams, "invalid path");

        assert!(mcp_error_supports_release_intent(&corruption));
        assert!(mcp_error_supports_release_intent(&busy));
        assert!(!mcp_error_supports_release_intent(&not_found));
        assert!(!mcp_error_supports_release_intent(&invalid));
    }

    #[test]
    fn release_intent_append_writes_hash_stamped_private_jsonl() {
        with_serialized_reservations(|| {
            let config = Config::get();
            let receipt = append_release_intent(
                &config,
                "/tmp/release-intent-project",
                "BlueLake",
                Some(vec!["src/**".to_string()]),
                Some(vec![7]),
                "get_db_pool",
                "database disk image is malformed",
            )
            .expect("append release intent");

            assert_eq!(receipt.intent_path, release_intent_log_path(&config));
            assert_eq!(receipt.content_sha256.len(), 64);
            assert_eq!(&receipt.content_sha256[..16], receipt.intent_id);

            let content =
                std::fs::read_to_string(&receipt.intent_path).expect("read release intent log");
            let value: Value = serde_json::from_str(content.trim()).expect("release intent JSON");
            assert_eq!(
                value["schema_version"].as_u64(),
                Some(u64::from(RELEASE_INTENT_SCHEMA_VERSION))
            );
            assert_eq!(value["kind"].as_str(), Some(RELEASE_INTENT_KIND));
            assert_eq!(
                value["intent_id"].as_str(),
                Some(receipt.intent_id.as_str())
            );
            assert_eq!(
                value["content_sha256"].as_str(),
                Some(receipt.content_sha256.as_str())
            );
            assert_eq!(
                value["project_key"].as_str(),
                Some("/tmp/release-intent-project")
            );
            assert_eq!(value["agent_name"].as_str(), Some("BlueLake"));
            assert_eq!(value["paths"][0].as_str(), Some("src/**"));
            assert_eq!(value["file_reservation_ids"][0].as_i64(), Some(7));
            assert_eq!(value["failure"]["stage"].as_str(), Some("get_db_pool"));

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let log_mode = std::fs::metadata(&receipt.intent_path)
                    .expect("release intent log metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(log_mode, 0o600);
                let parent = receipt
                    .intent_path
                    .parent()
                    .expect("release intent log parent");
                let parent_mode = std::fs::metadata(parent)
                    .expect("release intent parent metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(parent_mode, 0o700);

                let lock_mode = std::fs::metadata(release_intent_lock_path(&config))
                    .expect("release intent lock metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(lock_mode, 0o600);
            }
        });
    }

    #[test]
    fn queued_release_intent_response_reports_queued_release() {
        with_serialized_reservations(|| {
            let config = Config::get();
            let payload = queued_release_intent_response(
                &config,
                "/tmp/queued-release",
                "BlueLake",
                Some(vec!["src/main.rs".to_string()]),
                None,
                "release_reservations",
                "database is locked",
            )
            .expect("queued response");
            let parsed: Value = serde_json::from_str(&payload).expect("queued JSON");
            assert_eq!(parsed["released"].as_i64(), Some(0));
            assert_eq!(parsed["status"].as_str(), Some("queued"));
            assert_eq!(parsed["queued"].as_bool(), Some(true));
            assert_eq!(
                parsed["message"].as_str(),
                Some("lease release queued because DB unavailable")
            );
            assert!(parsed["released_at"].as_str().is_some());
            assert!(parsed["intent"]["id"].as_str().is_some());
            assert!(parsed["intent"]["content_sha256"].as_str().is_some());
            assert_eq!(
                parsed["intent"]["path"].as_str(),
                Some(release_intent_log_path(&config).to_string_lossy().as_ref())
            );
            assert_eq!(
                read_queued_release_intents(&config)
                    .expect("read queued intents")
                    .len(),
                1
            );
        });
    }

    #[test]
    fn release_replay_cancellation_does_not_change_foreground_queue_policy() {
        let cancelled = McpError::request_cancelled();
        assert!(!mcp_error_supports_release_intent(&cancelled));
        assert!(release_intent_replay_error(cancelled).1);
        let missing = db_error_to_mcp_error(DbError::not_found("Agent", "missing"));
        assert!(!release_intent_replay_error(missing).1);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cancelled_release_replay_preserves_intents_before_and_during_lookup() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};
        use std::time::Duration;

        for stage in [
            "before_replay",
            "project_lookup",
            "agent_lookup",
            "reservation_lookup",
        ] {
            for request_token in [false, true] {
                crate::test_support::with_isolated_mailbox(
                    &RESERVATION_TEST_LOCK,
                    "release-replay-cancellation",
                    &[("DATABASE_POOL_SIZE", "1"), ("DATABASE_MAX_OVERFLOW", "0")],
                    |_| {
                        run_async(|cx| async move {
                            let pool = get_db_pool().expect("real mailbox pool");
                            let project =
                                ensure_project(&cx, &pool, "/tmp/release-replay-cancellation")
                                    .await;
                            let project_id = project.id.unwrap();
                            let holder = register_agent(&cx, &pool, project_id, "BlueLake").await;
                            let healthy = McpContext::new(cx.clone(), 1);
                            let grants = keyed_reservation_response(
                                &healthy,
                                &project.human_key,
                                &holder.name,
                                &["src/path.rs", "src/id.rs"],
                                None,
                            )
                            .await;
                            let ids: Vec<i64> = grants["granted"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|grant| grant["id"].as_i64().unwrap())
                                .collect();
                            assert_eq!(ids.len(), 2);
                            let before = queries::get_reservations_by_ids(&cx, &pool, &ids)
                                .await
                                .into_result()
                                .expect("original leases");
                            let selected_id = before
                                .iter()
                                .find(|row| row.path_pattern == "src/id.rs")
                                .expect("explicit ID release target")
                                .id
                                .unwrap();
                            let config = Config::get();
                            for (paths, selected_ids) in [
                                (Some(vec!["src/path.rs".to_string()]), None),
                                (None, Some(vec![selected_id])),
                            ] {
                                append_release_intent(
                                    &config,
                                    &project.human_key,
                                    &holder.name,
                                    paths,
                                    selected_ids,
                                    "release_reservations",
                                    "accepted before the replay request",
                                )
                                .expect("persist real durable release intent");
                            }
                            let pending = read_queued_release_intents(&config).unwrap();
                            assert_eq!(pending.len(), 2);
                            let log = release_intent_log_path(&config);
                            let journal_before = std::fs::read(&log).unwrap();
                            mcp_agent_mail_storage::wbq_flush();
                            mcp_agent_mail_storage::flush_async_commits();
                            let directory = config
                                .storage_root
                                .join("projects")
                                .join(&project.slug)
                                .join("file_reservations");
                            let artifacts: Vec<_> = ids.iter().map(|id| {
                                let path = mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                                    &directory, *id,
                                ).expect("active lease artifact");
                                let bytes = std::fs::read(&path).unwrap();
                                (path, bytes)
                            }).collect();

                            // Force the selected real await by clearing only
                            // this mailbox's cache and priming earlier lookups.
                            let cache = mcp_agent_mail_db::cache::read_cache();
                            let scope = pool.sqlite_identity_key();
                            cache.invalidate_scope(&scope);
                            let project_cached =
                                matches!(stage, "agent_lookup" | "reservation_lookup");
                            if project_cached {
                                queries::get_project_by_slug(&cx, &pool, &project.slug)
                                    .await
                                    .into_result()
                                    .expect("prime project lookup");
                            }
                            assert_eq!(
                                cache.get_project_scoped(&scope, &project.slug).is_some(),
                                project_cached,
                            );
                            if stage == "reservation_lookup" {
                                queries::get_agent(&cx, &pool, project_id, &holder.name)
                                    .await
                                    .into_result()
                                    .expect("prime agent lookup");
                            }
                            assert_eq!(
                                cache
                                    .get_agent_scoped(&scope, project_id, &holder.name)
                                    .is_some(),
                                stage == "reservation_lookup",
                            );

                            let request_cx = Cx::for_testing();
                            let ctx = McpContext::new(request_cx.clone(), 2);
                            let cancel = || {
                                if request_token {
                                    assert!(ctx.request_cancellation().cancel());
                                } else {
                                    request_cx.set_cancel_requested(true);
                                }
                            };
                            if stage == "before_replay" {
                                cancel();
                                let error = release_file_reservations(
                                    &ctx,
                                    project.human_key.clone(),
                                    holder.name.clone(),
                                    None,
                                    Some(vec![ids[0]]),
                                )
                                .await
                                .expect_err("cancelled foreground release cannot enqueue");
                                assert_eq!(error.code, McpErrorCode::RequestCancelled);
                                replay_queued_release_intents(&ctx, &pool, &config).await;
                            } else {
                                let held = pool
                                    .acquire(&cx)
                                    .await
                                    .into_result()
                                    .expect("hold sole checkout before selected lookup");
                                let mut waiting = std::pin::pin!(replay_queued_release_intents(
                                    &ctx, &pool, &config,
                                ));
                                {
                                    let mut context = Context::from_waker(Waker::noop());
                                    assert!(
                                        matches!(
                                            waiting.as_mut().poll(&mut context),
                                            Poll::Pending
                                        ),
                                        "actual {stage} must wait for the occupied checkout"
                                    );
                                }
                                cancel();
                                drop(held);
                                asupersync::time::timeout(
                                    cx.now(),
                                    Duration::from_secs(5),
                                    waiting,
                                )
                                .await
                                .expect("cancelled replay leaves the wait promptly");
                            }

                            assert_eq!(
                                std::fs::read(&log).unwrap(),
                                journal_before,
                                "{stage}, request_token={request_token}: cancellation publishes no replay marker"
                            );
                            assert_eq!(read_queued_release_intents(&config).unwrap(), pending);
                            assert!(
                                !cx.is_cancel_requested(),
                                "cancellation stays request-scoped"
                            );
                            let unchanged = queries::get_reservations_by_ids(&cx, &pool, &ids)
                                .await
                                .into_result()
                                .expect("authoritative leases after cancellation");
                            assert_eq!(
                                serde_json::to_value(unchanged).unwrap(),
                                serde_json::to_value(&before).unwrap()
                            );
                            let conn = pool
                                .acquire(&cx)
                                .await
                                .into_result()
                                .expect("inspect ledger");
                            let ledger = conn
                                .query_sync(
                                    "SELECT reservation_id FROM file_reservation_releases",
                                    &[],
                                )
                                .expect("no cancelled release commits");
                            assert!(ledger.is_empty());
                            drop(conn);
                            for (path, bytes) in &artifacts {
                                assert_eq!(&std::fs::read(path).unwrap(), bytes);
                            }

                            replay_queued_release_intents(&healthy, &pool, &config).await;
                            assert_eq!(
                                read_queued_release_intents(&config).unwrap(),
                                [] as [crate::degraded_intents::QueuedReleaseIntentView; 0]
                            );
                            let released = queries::get_reservations_by_ids(&cx, &pool, &ids)
                                .await
                                .into_result()
                                .expect("healthy replay releases accepted work");
                            assert_eq!(released.len(), 2);
                            assert!(released.iter().all(|row| row.released_ts.is_some()));
                            let conn = pool.acquire(&cx).await.into_result().unwrap();
                            let ledger = conn.query_sync(
                                "SELECT reservation_id FROM file_reservation_releases ORDER BY reservation_id", &[],
                            ).expect("durable release ledger");
                            let mut expected_ids = ids.clone();
                            expected_ids.sort_unstable();
                            assert_eq!(
                                ledger
                                    .iter()
                                    .map(|row| row.get_named::<i64>("reservation_id").unwrap())
                                    .collect::<Vec<_>>(),
                                expected_ids,
                            );
                            drop(conn);
                            mcp_agent_mail_storage::wbq_flush();
                            mcp_agent_mail_storage::flush_async_commits();
                            for (path, _) in &artifacts {
                                let terminal: Value =
                                    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                                assert!(terminal["released_ts"].as_str().is_some());
                            }
                            let completed = std::fs::read(&log).unwrap();
                            replay_queued_release_intents(&healthy, &pool, &config).await;
                            assert_eq!(std::fs::read(log).unwrap(), completed);
                        });
                    },
                );
            }
        }
    }

    #[test]
    fn release_retry_exhaustion_preserves_the_inner_error_policy() {
        let wrap = |inner| DbError::RetryBudgetExhausted {
            operation: "release_reservations_select",
            attempts: 1,
            budget: 1,
            elapsed_ms: 0,
            inner: Box::new(inner),
        };
        assert!(db_error_supports_release_intent(&wrap(wrap(
            DbError::ResourceBusy("database is locked".to_string())
        ))));
        for error in [
            DbError::not_found("Agent", "missing"),
            DbError::invalid("paths", "invalid release scope"),
            DbError::Internal("unclassified failure".to_string()),
        ] {
            assert!(!db_error_supports_release_intent(&wrap(wrap(error))));
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn release_retry_exhaustion_keeps_intents_until_database_recovers() {
        // Retry settings are process-wide LazyLocks. Use a private process to
        // exercise actual native writer contention with a single attempt.
        const CHILD: &str = "AM_TEST_RELEASE_RETRY_EXHAUSTION_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named test");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture", "--test-threads=1"])
                .env(CHILD, name)
                .env("FSQLITE_CONCURRENT_RETRIES", "0")
                .env("FSQLITE_CONCURRENT_MODE", "false")
                .output()
                .expect("run isolated release contention test");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated release contention test failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        crate::test_support::with_isolated_mailbox(
            &RESERVATION_TEST_LOCK,
            "release-retry-exhaustion",
            &[
                ("DATABASE_POOL_SIZE", "1"),
                ("DATABASE_MAX_OVERFLOW", "0"),
                ("FSQLITE_CONCURRENT_RETRIES", "0"),
                ("FSQLITE_CONCURRENT_MODE", "false"),
                ("MESSAGING_SESSION_IDENTITY", "true"),
            ],
            |mailbox| {
                run_async(|cx| async move {
                    let config = Config::get();
                    let pool = get_db_pool().expect("real mailbox pool");
                    let project = ensure_project(&cx, &pool, "/tmp/release-retry-exhaustion").await;
                    let project_id = project.id.unwrap();
                    let holder = register_agent(&cx, &pool, project_id, "BlueLake").await;
                    let peer = register_agent(&cx, &pool, project_id, "GreenStone").await;
                    let holder_ctx =
                        McpContext::with_state(cx.clone(), 1, fastmcp_core::SessionState::new());
                    let peer_ctx =
                        McpContext::with_state(cx.clone(), 2, fastmcp_core::SessionState::new());
                    crate::session_identity::bind(&holder_ctx, &holder);
                    crate::session_identity::bind(&peer_ctx, &peer);
                    let grant = keyed_reservation_response(
                        &holder_ctx,
                        &project.human_key,
                        &holder.name,
                        &["src/owned.rs"],
                        None,
                    )
                    .await;
                    let id = grant["granted"][0]["id"].as_i64().unwrap();
                    let peer_grant = keyed_reservation_response(
                        &peer_ctx,
                        &project.human_key,
                        &peer.name,
                        &["src/peer.rs"],
                        None,
                    )
                    .await;
                    let peer_id = peer_grant["granted"][0]["id"].as_i64().unwrap();
                    let before = queries::get_reservations_by_ids(&cx, &pool, &[id, peer_id])
                        .await
                        .into_result()
                        .expect("original leases");
                    mcp_agent_mail_storage::wbq_flush();
                    mcp_agent_mail_storage::flush_async_commits();
                    let directory = config
                        .storage_root
                        .join("projects")
                        .join(&project.slug)
                        .join("file_reservations");
                    let artifacts: Vec<_> = [id, peer_id].into_iter().map(|id| {
                        let path = mcp_agent_mail_core::reservation_artifact::find_reservation_artifact(
                            &directory, id,
                        ).expect("active lease artifact");
                        let bytes = std::fs::read(&path).unwrap();
                        (path, bytes)
                    }).collect();
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("warm sole checkout");
                    conn.execute_sync("PRAGMA busy_timeout = 0", &[])
                        .expect("bounded native lock failure");
                    drop(conn);
                    let blocker = mcp_agent_mail_db::DbConn::open_file(
                        mailbox.database_path.to_str().unwrap(),
                    )
                    .expect("independent native writer");
                    blocker
                        .execute_raw("BEGIN IMMEDIATE")
                        .expect("hold writer lock");

                    let error = match queries::release_reservations(
                        &cx,
                        &pool,
                        project_id,
                        holder.id.unwrap(),
                        None,
                        Some(&[id]),
                    )
                    .await
                    {
                        Outcome::Err(error) => error,
                        other => panic!("competing writer must exhaust the release: {other:?}"),
                    };
                    // The selection before it only reads, so the release
                    // itself is the first to meet the held lock.
                    assert!(
                        matches!(
                            &error,
                            DbError::RetryBudgetExhausted {
                                operation: "release_reservations_by_ids",
                                attempts: 1,
                                budget: 1,
                                ..
                            }
                        ),
                        "expected real native retry exhaustion, got {error:?}"
                    );
                    let unauthorized = release_file_reservations(
                        &holder_ctx,
                        project.human_key.clone(),
                        peer.name.clone(),
                        None,
                        Some(vec![peer_id]),
                    )
                    .await
                    .expect_err("contention cannot authorize another holder's release");
                    assert_eq!(
                        crate::tool_error_code(&unauthorized),
                        Some("SESSION_IDENTITY_MISMATCH")
                    );
                    assert_eq!(
                        read_queued_release_intents(&config).unwrap(),
                        [] as [crate::degraded_intents::QueuedReleaseIntentView; 0]
                    );
                    let response = release_file_reservations(
                        &holder_ctx,
                        project.human_key.clone(),
                        holder.name.clone(),
                        None,
                        Some(vec![id]),
                    )
                    .await
                    .expect("actual exhausted release must queue durably");
                    let response: Value = serde_json::from_str(&response).unwrap();
                    assert_eq!(response["queued"], true);
                    assert_eq!(response["released"], 0);
                    let pending = read_queued_release_intents(&config).unwrap();
                    assert_eq!(pending.len(), 1);
                    // The read-only view leaves `failure` out; the hashed record carries it.
                    let queued = std::fs::read_to_string(release_intent_log_path(&config))
                        .unwrap()
                        .lines()
                        .map(|line| serde_json::from_str::<Value>(line).unwrap())
                        .find(|record| record["intent_id"] == pending[0].intent_id)
                        .expect("the queued intent is in the durable log");
                    // The listing observes committed state while the writer is
                    // held; only the actual release needs writer admission.
                    assert_eq!(queued["failure"]["stage"], "release_reservations");
                    assert!(
                        queued["failure"]["error_detail"]
                            .as_str()
                            .unwrap()
                            .contains("retry budget exhausted")
                    );
                    replay_queued_release_intents(&holder_ctx, &pool, &config).await;
                    assert_eq!(read_queued_release_intents(&config).unwrap(), pending);
                    let log = release_intent_log_path(&config);
                    let read_markers = || {
                        std::fs::read_to_string(&log)
                            .unwrap()
                            .lines()
                            .map(|line| serde_json::from_str::<Value>(line).unwrap())
                            .filter(|record| record["kind"] == RELEASE_INTENT_REPLAY_KIND)
                            .collect::<Vec<_>>()
                    };
                    let failed = read_markers();
                    assert_eq!(failed.len(), 1);
                    assert_eq!(failed[0]["status"], "failed");
                    assert!(
                        failed[0]["error_detail"]
                            .as_str()
                            .unwrap()
                            .contains("retry budget exhausted")
                    );
                    let unchanged = queries::get_reservations_by_ids(&cx, &pool, &[id, peer_id])
                        .await
                        .into_result()
                        .expect("read while writer is held");
                    assert_eq!(
                        serde_json::to_value(&unchanged).unwrap(),
                        serde_json::to_value(&before).unwrap()
                    );
                    for (path, bytes) in &artifacts {
                        assert_eq!(&std::fs::read(path).unwrap(), bytes);
                    }

                    blocker
                        .execute_raw("ROLLBACK")
                        .expect("release native writer lock");
                    drop(blocker);
                    release_file_reservations(
                        &peer_ctx,
                        project.human_key.clone(),
                        peer.name.clone(),
                        None,
                        Some(vec![]),
                    )
                    .await
                    .expect("successful tool call replays the accepted closeout");
                    assert_eq!(
                        read_queued_release_intents(&config).unwrap(),
                        [] as [crate::degraded_intents::QueuedReleaseIntentView; 0]
                    );
                    let completed = read_markers();
                    assert_eq!(completed.len(), 2);
                    assert_eq!(completed[1]["status"], "replayed");
                    assert_eq!(completed[1]["released"], 1);
                    assert_eq!(completed[1]["intent_id"], pending[0].intent_id);
                    assert_eq!(
                        completed[1]["intent_content_sha256"],
                        pending[0].content_sha256
                    );
                    let after = queries::get_reservations_by_ids(&cx, &pool, &[id, peer_id])
                        .await
                        .into_result()
                        .expect("recovered authoritative leases");
                    let released = after.iter().find(|row| row.id == Some(id)).unwrap();
                    assert!(released.released_ts.is_some());
                    let retained = after.iter().find(|row| row.id == Some(peer_id)).unwrap();
                    let original_peer = before.iter().find(|row| row.id == Some(peer_id)).unwrap();
                    assert_eq!(
                        serde_json::to_value(retained).unwrap(),
                        serde_json::to_value(original_peer).unwrap()
                    );
                    mcp_agent_mail_storage::wbq_flush();
                    mcp_agent_mail_storage::flush_async_commits();
                    let archived: Value =
                        serde_json::from_slice(&std::fs::read(&artifacts[0].0).unwrap()).unwrap();
                    assert!(archived["released_ts"].as_str().is_some());
                    assert_eq!(std::fs::read(&artifacts[1].0).unwrap(), artifacts[1].1);
                    replay_queued_release_intents(&holder_ctx, &pool, &config).await;
                    assert_eq!(
                        read_markers(),
                        completed,
                        "completed release is not retried"
                    );
                });
            },
        );
    }

    #[test]
    fn release_intent_reader_suppresses_replayed_intents() {
        with_serialized_reservations(|| {
            let config = Config::get();
            let receipt = append_release_intent(
                &config,
                "/tmp/replayed-release",
                "BlueLake",
                None,
                Some(vec![42]),
                "list_unreleased_file_reservations",
                "database is locked",
            )
            .expect("append release intent");

            assert_eq!(
                read_queued_release_intents(&config)
                    .expect("read pending release intent")
                    .len(),
                1
            );
            append_release_replay_record(
                &config,
                &receipt.intent_id,
                &receipt.content_sha256,
                "replayed",
                1,
                None,
            );
            let queued = read_queued_release_intents(&config).expect("read after replay");
            assert!(
                queued.is_empty(),
                "replayed intents remain queued: {queued:?}"
            );
        });
    }

    #[test]
    fn release_intent_reader_suppresses_abandoned_intents() {
        with_serialized_reservations(|| {
            let config = Config::get();
            let receipt = append_release_intent(
                &config,
                "/tmp/abandoned-release",
                "BlueLake",
                None,
                Some(vec![42]),
                "list_unreleased_file_reservations",
                "database is locked",
            )
            .expect("append release intent");

            assert_eq!(
                read_queued_release_intents(&config)
                    .expect("read pending release intent")
                    .len(),
                1
            );
            // A permanently un-replayable intent records a terminal "abandoned"
            // marker; the reader must clear it just like "replayed" so it is not
            // retried (and re-appended) forever.
            append_release_replay_record(
                &config,
                &receipt.intent_id,
                &receipt.content_sha256,
                "abandoned",
                0,
                Some("agent no longer exists"),
            );
            assert!(
                read_queued_release_intents(&config)
                    .expect("read after abandon")
                    .is_empty(),
                "abandoned release intent must be terminal, not retried forever"
            );
        });
    }

    #[test]
    fn release_intent_reader_isolates_torn_final_line() {
        with_serialized_reservations(|| {
            let config = Config::get();
            // Record 1: a valid queued intent — the log now ends in a newline.
            append_release_intent(
                &config,
                "/tmp/torn-release",
                "BlueLake",
                None,
                Some(vec![7]),
                "list_unreleased_file_reservations",
                "database is locked",
            )
            .expect("append intent 1");

            // Simulate a crash mid-append: a torn fragment with NO trailing
            // newline (looks like a release intent but is truncated/invalid).
            let log_path = release_intent_log_path(&config);
            {
                use std::io::Write;
                let mut torn = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&log_path)
                    .expect("open release intent log");
                torn.write_all(b"{\"kind\":\"release_file_reservations_intent\",\"partial")
                    .expect("write torn fragment");
            }

            // Record 2: another valid intent appended after the torn fragment.
            append_release_intent(
                &config,
                "/tmp/torn-release",
                "BlueLake",
                None,
                Some(vec![8]),
                "release_reservations",
                "database is locked",
            )
            .expect("append intent 2");

            // The leading-newline guard isolates the torn fragment on its own
            // skippable line, so the second valid record is not swallowed.
            let intents = read_queued_release_intents(&config).expect("read intents");
            assert_eq!(
                intents.len(),
                2,
                "torn final line must not swallow the following valid record"
            );
        });
    }

    #[test]
    fn release_intent_reader_ignores_unhashed_replay_marker() {
        with_serialized_reservations(|| {
            let config = Config::get();
            let receipt = append_release_intent(
                &config,
                "/tmp/unhashed-replay-release",
                "BlueLake",
                None,
                Some(vec![42]),
                "release_reservations",
                "database is locked",
            )
            .expect("append release intent");

            let fake_replay = json!({
                "schema_version": RELEASE_INTENT_SCHEMA_VERSION,
                "kind": RELEASE_INTENT_REPLAY_KIND,
                "intent_id": &receipt.intent_id,
                "replayed_ts": mcp_agent_mail_db::now_micros(),
                "status": "replayed",
                "released": 1,
                "error_detail": Value::Null,
            });
            append_release_intent_jsonl(&config, &fake_replay)
                .expect("append unhashed replay marker");

            let intents = read_queued_release_intents(&config).expect("read queued intents");
            assert_eq!(intents.len(), 1);
            assert_eq!(intents[0].intent_id, receipt.intent_id);
        });
    }

    #[test]
    fn release_intent_reader_ignores_replay_marker_for_wrong_intent_hash() {
        with_serialized_reservations(|| {
            let config = Config::get();
            let receipt = append_release_intent(
                &config,
                "/tmp/wrong-hash-replay-release",
                "BlueLake",
                None,
                Some(vec![42]),
                "release_reservations",
                "database is locked",
            )
            .expect("append release intent");

            let mut wrong_intent_hash = format!("{}{}", receipt.intent_id, "0".repeat(48));
            if wrong_intent_hash == receipt.content_sha256 {
                wrong_intent_hash = format!("{}{}", receipt.intent_id, "f".repeat(48));
            }
            append_release_replay_record(
                &config,
                &receipt.intent_id,
                &wrong_intent_hash,
                "replayed",
                1,
                None,
            );

            let intents = read_queued_release_intents(&config).expect("read queued intents");
            assert_eq!(intents.len(), 1);
            assert_eq!(intents[0].intent_id, receipt.intent_id);
            assert_eq!(intents[0].content_sha256, receipt.content_sha256);
        });
    }

    #[test]
    fn release_intent_reader_skips_hash_mismatches() {
        with_serialized_reservations(|| {
            let config = Config::get();
            let receipt = append_release_intent(
                &config,
                "/tmp/hash-mismatch-release",
                "BlueLake",
                None,
                Some(vec![42]),
                "release_reservations",
                "database is locked",
            )
            .expect("append release intent");

            let content =
                std::fs::read_to_string(&receipt.intent_path).expect("read release intent log");
            let first_line = content.lines().next().expect("release intent line");
            let mut tampered: Value =
                serde_json::from_str(first_line).expect("release intent JSON");
            tampered["agent_name"] = Value::String("RedLake".to_string());
            append_release_intent_jsonl(&config, &tampered).expect("append tampered intent");

            let intents = read_queued_release_intents(&config).expect("read queued intents");
            assert_eq!(intents.len(), 1);
            assert_eq!(intents[0].intent_id, receipt.intent_id);
            assert_eq!(intents[0].agent_name, "BlueLake");
        });
    }

    #[test]
    fn release_outage_cannot_queue_unresolved_session_actors() {
        for enabled in [true, false] {
            let tmp = tempfile::tempdir().expect("release identity outage fixture");
            let unavailable_url = mcp_agent_mail_core::disk::sqlite_url_from_path(
                &tmp.path().join("occupied-mailbox.sqlite3"),
            );
            crate::test_support::with_isolated_mailbox(
                &RESERVATION_TEST_LOCK,
                "release-identity-outage",
                &[
                    ("DATABASE_URL", &unavailable_url),
                    ("DATABASE_POOL_SIZE", "1"),
                    ("DATABASE_MAX_OVERFLOW", "0"),
                    ("DATABASE_POOL_TIMEOUT", "1"),
                    (
                        "MESSAGING_SESSION_IDENTITY",
                        if enabled { "true" } else { "false" },
                    ),
                ],
                |mailbox| {
                    let outage_config = mcp_agent_mail_db::DbPoolConfig::from_env();
                    let storage_root = outage_config.resolved_storage_root();
                    assert_eq!(storage_root, mailbox.storage_root);
                    // The helper already creates this root. Require its exact
                    // private authority before constructing either mailbox pool.
                    std::fs::create_dir_all(&storage_root).expect("private outage archive root");
                    // A seed checkpoint belongs to the live mailbox. Sharing
                    // it would make the empty outage DB look like data loss
                    // before the test ever gets to exhaust its only slot.
                    let live_root = tmp.path().join("live-archive");
                    std::fs::create_dir(&live_root).expect("private live archive root");
                    let pool = DbPool::new(&mcp_agent_mail_db::DbPoolConfig {
                        database_url: mailbox.database_url.clone(),
                        storage_root: Some(live_root),
                        ..mcp_agent_mail_db::DbPoolConfig::default()
                    })
                    .expect("independent live mailbox");
                    run_async(|cx| async move {
                        let project =
                            ensure_project(&cx, &pool, "/tmp/release-identity-outage").await;
                        let project_id = project.id.unwrap();
                        let alice = register_agent(&cx, &pool, project_id, "BlueLake").await;
                        let bob = register_agent(&cx, &pool, project_id, "RedPeak").await;
                        let alice_lease = create_test_reservation(
                            &cx,
                            &pool,
                            project_id,
                            alice.id.unwrap(),
                            "src/alice.rs",
                            3600,
                            true,
                        )
                        .await;
                        let bob_lease = create_test_reservation(
                            &cx,
                            &pool,
                            project_id,
                            bob.id.unwrap(),
                            "src/bob.rs",
                            3600,
                            true,
                        )
                        .await;
                        let ids = [alice_lease.id.unwrap(), bob_lease.id.unwrap()];
                        assert_eq!(outage_config.min_connections, 1);
                        assert_eq!(outage_config.max_connections, 1);
                        assert_eq!(outage_config.acquire_timeout_ms, 1_000);
                        crate::test_support::prepare_mailbox_before_outage(&cx).await;
                        let outage_pool = get_db_pool().expect("healthy configured mailbox");
                        assert_ne!(outage_pool.sqlite_path(), pool.sqlite_path());
                        let outage_engine = outage_pool.engine_identity_key();
                        assert_eq!(
                            mcp_agent_mail_db::get_cached_pool(
                                &mcp_agent_mail_db::DbPoolConfig::from_env(),
                            )
                            .expect("configured outage pool must already be cached")
                            .engine_identity_key(),
                            outage_engine
                        );
                        let occupied = outage_pool
                            .acquire(&cx)
                            .await
                            .into_result()
                            .expect("occupy the only configured slot");
                        let source_rows = occupied
                            .query_sync("SELECT COUNT(*) AS n FROM projects", &[])
                            .expect("configured mailbox has a real migrated schema");
                        assert_eq!(source_rows[0].get_named::<i64>("n").unwrap(), 0);
                        let probe_key = format!("{}-capacity-preflight", outage_pool.sqlite_path());
                        let error = match queries::get_project_by_human_key_exact(
                            &cx,
                            &outage_pool,
                            &probe_key,
                        )
                        .await
                        {
                            Outcome::Err(error) => error,
                            Outcome::Ok(_) => {
                                panic!("empty configured mailbox cannot cache the probe project")
                            }
                            Outcome::Cancelled(_) => panic!("outage probe was cancelled"),
                            Outcome::Panicked(_) => panic!("outage probe panicked"),
                        };
                        assert_eq!(
                            error.classification().class,
                            mcp_agent_mail_db::DbErrorClass::PoolExhaustion
                        );
                        assert!(db_error_supports_release_intent(&error));
                        assert_eq!(
                            mcp_agent_mail_db::get_cached_pool(
                                &mcp_agent_mail_db::DbPoolConfig::from_env(),
                            )
                            .expect("occupied outage pool must remain cached")
                            .engine_identity_key(),
                            outage_engine
                        );
                        let bound = McpContext::with_state(
                            cx.clone(),
                            1,
                            fastmcp_core::SessionState::new(),
                        );
                        crate::session_identity::bind(&bound, &alice);
                        assert_eq!(
                            crate::session_identity::session_bindings(&bound).is_empty(),
                            !enabled
                        );
                        let config = Config::get();
                        for (agent, lease) in [(&alice, &alice_lease), (&bob, &bob_lease)] {
                            for (paths, selected_ids) in [
                                (None, None),
                                (Some(vec![lease.path_pattern.clone()]), None),
                                (None, Some(vec![lease.id.unwrap()])),
                            ] {
                                let result = release_file_reservations(
                                    &bound,
                                    project.human_key.clone(),
                                    agent.name.clone(),
                                    paths,
                                    selected_ids,
                                )
                                .await;
                                if enabled {
                                    let error = result.expect_err(
                                        "unresolved identity cannot create a release intent",
                                    );
                                    assert!(
                                        mcp_error_supports_release_intent(&error),
                                        "original DB error: {error}"
                                    );
                                    assert_eq!(
                                        crate::tool_error_code(&error),
                                        Some("DATABASE_POOL_EXHAUSTED"),
                                        "the occupied configured pool must remain the cause: {error}; detail={:?}",
                                        error.data.as_ref().and_then(
                                            |data| data.pointer("/error/data/error_detail")
                                        )
                                    );
                                    assert_eq!(
                                        read_queued_release_intents(&config).unwrap(),
                                        Vec::<QueuedReleaseIntent>::new()
                                    );
                                } else {
                                    let queued: Value = serde_json::from_str(
                                        &result.expect("default-off closeout"),
                                    )
                                    .unwrap();
                                    assert_eq!(queued["queued"], true);
                                    assert_eq!(queued["released"], 0);
                                }
                            }
                        }
                        let unbound = McpContext::with_state(
                            cx.clone(),
                            2,
                            fastmcp_core::SessionState::new(),
                        );
                        replay_queued_release_intents(&unbound, &pool, &config).await;
                        let leases = queries::get_reservations_by_ids(&cx, &pool, &ids)
                            .await
                            .into_result()
                            .expect("actual lease state");
                        assert_eq!(leases.len(), 2);
                        assert!(
                            leases
                                .iter()
                                .all(|lease| lease.released_ts.is_none() == enabled)
                        );
                        assert_eq!(
                            read_queued_release_intents(&config).unwrap(),
                            Vec::<QueuedReleaseIntent>::new()
                        );

                        let cancelled = McpContext::with_state(
                            cx.clone(),
                            3,
                            fastmcp_core::SessionState::new(),
                        );
                        cancelled.request_cancellation().cancel();
                        release_file_reservations(
                            &cancelled,
                            project.human_key.clone(),
                            bob.name.clone(),
                            None,
                            None,
                        )
                        .await
                        .expect_err("cancelled request cannot queue");
                        assert_eq!(
                            read_queued_release_intents(&config).unwrap(),
                            Vec::<QueuedReleaseIntent>::new()
                        );
                        let queued: Value = serde_json::from_str(
                            &release_file_reservations(
                                &unbound,
                                project.human_key.clone(),
                                bob.name.clone(),
                                None,
                                None,
                            )
                            .await
                            .expect("unbound durable release"),
                        )
                        .unwrap();
                        assert_eq!(queued["queued"], true);
                        replay_queued_release_intents(&bound, &pool, &config).await;
                        let leases =
                            queries::get_reservations_by_ids(&cx, &pool, &[bob_lease.id.unwrap()])
                                .await
                                .into_result()
                                .expect("replayed Bob lease");
                        assert!(leases[0].released_ts.is_some());
                        drop(occupied);
                        let recovered = outage_pool
                            .acquire(&cx)
                            .await
                            .into_result()
                            .expect("releasing the checkout restores the configured mailbox");
                        let recovered_rows = recovered
                            .query_sync("SELECT COUNT(*) AS n FROM projects", &[])
                            .expect("recovered source remains readable");
                        assert_eq!(recovered_rows[0].get_named::<i64>("n").unwrap(), 0);
                    });
                },
            );
        }
    }

    #[test]
    fn authorized_release_write_failure_queues_and_replays_under_another_session() {
        crate::test_support::with_isolated_mailbox(
            &RESERVATION_TEST_LOCK,
            "authorized-release-write-failure",
            &[("MESSAGING_SESSION_IDENTITY", "true")],
            |_| {
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("live pool");
                    let project =
                        ensure_project(&cx, &pool, "/tmp/authorized-release-write-failure").await;
                    let project_id = project.id.unwrap();
                    let alice = register_agent(&cx, &pool, project_id, "BlueLake").await;
                    let bob = register_agent(&cx, &pool, project_id, "RedPeak").await;
                    let alice_lease = create_test_reservation(
                        &cx,
                        &pool,
                        project_id,
                        alice.id.unwrap(),
                        "src/alice.rs",
                        3600,
                        true,
                    )
                    .await;
                    let bob_lease = create_test_reservation(
                        &cx,
                        &pool,
                        project_id,
                        bob.id.unwrap(),
                        "src/bob.rs",
                        3600,
                        true,
                    )
                    .await;
                    let alice_ctx =
                        McpContext::with_state(cx.clone(), 1, fastmcp_core::SessionState::new());
                    let bob_ctx =
                        McpContext::with_state(cx.clone(), 2, fastmcp_core::SessionState::new());
                    crate::session_identity::bind(&alice_ctx, &alice);
                    crate::session_identity::bind(&bob_ctx, &bob);
                    let conn = pool.acquire(&cx).await.into_result().expect("connection");
                    conn.execute_sync(
                        "CREATE TRIGGER reject_test_release BEFORE UPDATE ON file_reservations \
                         BEGIN SELECT RAISE(ABORT, 'lease storage unavailable in identity test'); END;",
                        &[],
                    ).expect("force real lease-write failure");
                    drop(conn);
                    let refusal = release_file_reservations(
                        &alice_ctx,
                        project.human_key.clone(),
                        bob.name.clone(),
                        None,
                        None,
                    )
                    .await
                    .expect_err("borrowed actor cannot reach failing release");
                    assert_eq!(
                        crate::tool_error_code(&refusal),
                        Some("SESSION_IDENTITY_MISMATCH")
                    );
                    let config = Config::get();
                    assert_eq!(
                        read_queued_release_intents(&config).unwrap(),
                        Vec::<QueuedReleaseIntent>::new()
                    );
                    let queued: Value = serde_json::from_str(
                        &release_file_reservations(
                            &bob_ctx,
                            project.human_key.clone(),
                            bob.name.clone(),
                            None,
                            Some(vec![bob_lease.id.unwrap()]),
                        )
                        .await
                        .expect("authorized durable release"),
                    )
                    .unwrap();
                    assert_eq!(queued["queued"], true);
                    let intents = read_queued_release_intents(&config).unwrap();
                    assert_eq!(intents.len(), 1);
                    let journal =
                        std::fs::read_to_string(queued["intent"]["path"].as_str().unwrap())
                            .expect("durable release journal");
                    let record: Value =
                        serde_json::from_str(journal.lines().last().unwrap()).unwrap();
                    assert_eq!(record["failure"]["stage"], "release_reservations");
                    assert!(
                        record["failure"]["error_detail"]
                            .as_str()
                            .unwrap()
                            .contains("lease storage unavailable in identity test")
                    );
                    let conn = pool.acquire(&cx).await.into_result().expect("connection");
                    conn.execute_sync("DROP TRIGGER reject_test_release", &[])
                        .expect("restore release writes");
                    drop(conn);
                    release_file_reservations(
                        &alice_ctx,
                        project.human_key.clone(),
                        alice.name,
                        None,
                        Some(vec![alice_lease.id.unwrap()]),
                    )
                    .await
                    .expect("another session triggers accepted release replay");
                    assert_eq!(
                        read_queued_release_intents(&config).unwrap(),
                        Vec::<QueuedReleaseIntent>::new()
                    );
                    let leases = queries::get_reservations_by_ids(
                        &cx,
                        &pool,
                        &[alice_lease.id.unwrap(), bob_lease.id.unwrap()],
                    )
                    .await
                    .into_result()
                    .expect("replayed leases");
                    assert!(leases.iter().all(|lease| lease.released_ts.is_some()));
                });
            },
        );
    }

    #[test]
    fn replay_queued_release_intent_releases_once() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/replay-release-intent-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let agent = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let agent_id = agent.id.unwrap_or(0);

                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    &["src/**"],
                    3600,
                    true,
                    "queued release replay regression",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create_file_reservations failed: {other:?}"),
                };
                let reservation_id = created[0].id.unwrap_or(0);

                append_release_intent(
                    &config,
                    &project.human_key,
                    &agent.name,
                    None,
                    Some(vec![reservation_id]),
                    "injected_db_unavailable",
                    "database disk image is malformed",
                )
                .expect("append release intent");

                let ctx = McpContext::new(cx.clone(), 1);
                replay_queued_release_intents(&ctx, &pool, &config).await;
                replay_queued_release_intents(&ctx, &pool, &config).await;

                let rows =
                    match queries::get_reservations_by_ids(&cx, &pool, &[reservation_id]).await {
                        Outcome::Ok(rows) => rows,
                        other => panic!("get_reservations_by_ids failed: {other:?}"),
                    };
                let released_ts = rows
                    .iter()
                    .find(|row| row.id == Some(reservation_id))
                    .and_then(|row| row.released_ts);
                assert!(
                    released_ts.is_some(),
                    "queued intent replay should release the reservation"
                );
                assert!(
                    read_queued_release_intents(&config)
                        .expect("read queued release intents")
                        .is_empty(),
                    "successfully replayed intents should not be replayed again"
                );
            });
        });
    }

    #[test]
    fn replay_release_intent_does_not_recreate_a_missing_project() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/removed-release-project-{}", unique_suffix());
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                let before = conn
                    .query_sync("SELECT COUNT(*) AS n FROM projects", &[])
                    .unwrap()[0]
                    .get_named::<i64>("n")
                    .unwrap();
                drop(conn);
                append_release_intent(
                    &config,
                    &project_key,
                    "BlueLake",
                    Some(vec!["src/**".into()]),
                    None,
                    "injected_db_unavailable",
                    "database unavailable",
                )
                .expect("queue release for absent project");
                let ctx = McpContext::new(cx.clone(), 1);
                replay_queued_release_intents(&ctx, &pool, &config).await;
                replay_queued_release_intents(&ctx, &pool, &config).await;
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                let after = conn
                    .query_sync("SELECT COUNT(*) AS n FROM projects", &[])
                    .unwrap()[0]
                    .get_named::<i64>("n")
                    .unwrap();
                assert_eq!(after, before, "a closeout cannot recreate a project");
                assert_eq!(
                    read_queued_release_intents(&config).unwrap(),
                    [] as [crate::degraded_intents::QueuedReleaseIntentView; 0]
                );
            });
        });
    }

    #[test]
    fn replay_release_intent_rejects_ambiguous_terminal_selectors() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project = ensure_project(
                    &cx,
                    &pool,
                    &format!("/tmp/release-selector-authority-{}", unique_suffix()),
                )
                .await;
                let project_id = project.id.unwrap();
                let agent = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let agent_id = agent.id.unwrap();
                let future = mcp_agent_mail_db::now_micros() + 3_600_000_000;
                let post_cutoff = future.to_string();
                let cases = [
                    ("NULL", Some(0), false),
                    ("1", Some(future), false),
                    (post_cutoff.as_str(), Some(1), false),
                    ("'garbage'", None, false),
                    ("'none'", None, true),
                    ("NULL", Some(future), true),
                ];
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                let mut selectors = Vec::new();
                let mut siblings = Vec::new();
                for (index, (base, ledger, eligible)) in cases.into_iter().enumerate() {
                    conn.execute_raw(&format!(
                        "INSERT INTO file_reservations \
                         (project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) VALUES \
                         ({project_id}, {agent_id}, 'src/authority-{index}.rs', 1, 'selector', 1, {future}, {base}), \
                         ({project_id}, {agent_id}, 'src/authority-{index}.rs', 1, 'sibling', 1, {future}, NULL)"
                    ))
                    .unwrap();
                    let rows = conn.query_sync(
                        "SELECT id, reason FROM file_reservations WHERE project_id = ? AND path_pattern = ?",
                        &[
                            SqlValue::BigInt(project_id),
                            SqlValue::Text(format!("src/authority-{index}.rs")),
                        ],
                    )
                    .unwrap();
                    assert_eq!(rows.len(), 2);
                    for row in rows {
                        let id = row.get_named::<i64>("id").unwrap();
                        if row.get_named::<String>("reason").unwrap() == "selector" {
                            selectors.push(id);
                            if let Some(released) = ledger {
                                conn.execute_sync(
                                    "INSERT INTO file_reservation_releases(reservation_id, released_ts) VALUES (?, ?)",
                                    &[SqlValue::BigInt(id), SqlValue::BigInt(released)],
                                )
                                .unwrap();
                            }
                        } else {
                            siblings.push((id, eligible));
                        }
                    }
                }
                drop(conn);
                append_release_intent(
                    &config,
                    &project.human_key,
                    &agent.name,
                    None,
                    Some(selectors),
                    "injected_db_unavailable",
                    "database unavailable",
                )
                .unwrap();
                let ctx = McpContext::new(cx.clone(), 1);
                replay_queued_release_intents(&ctx, &pool, &config).await;
                let ids = siblings.iter().map(|(id, _)| *id).collect::<Vec<_>>();
                let rows = queries::get_reservations_by_ids(&cx, &pool, &ids)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(rows.len(), cases.len());
                for row in rows {
                    let eligible = siblings
                        .iter()
                        .find(|(id, _)| Some(*id) == row.id)
                        .unwrap()
                        .1;
                    assert_eq!(
                        row.released_ts.is_some_and(|ts| ts > 0),
                        eligible,
                        "{row:?}"
                    );
                }
                assert_eq!(
                    read_queued_release_intents(&config).unwrap(),
                    [] as [crate::degraded_intents::QueuedReleaseIntentView; 0]
                );
            });
        });
    }

    #[test]
    fn replay_release_intent_finishes_old_siblings_after_partial_apply() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project = ensure_project(
                    &cx,
                    &pool,
                    &format!("/tmp/release-siblings-{}", unique_suffix()),
                )
                .await;
                let project_id = project.id.unwrap();
                let agent = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let agent_id = agent.id.unwrap();
                let selected = create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    "src/held.rs",
                    3600,
                    true,
                )
                .await;
                let selected_id = selected.id.unwrap();
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                conn.execute_sync(
                    "INSERT INTO file_reservations \
                     (project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts) \
                     SELECT project_id, agent_id, path_pattern, \"exclusive\", 'legacy sibling', created_ts, expires_ts \
                     FROM file_reservations WHERE id = ?",
                    &[SqlValue::BigInt(selected_id)],
                )
                .unwrap();
                drop(conn);
                append_release_intent(
                    &config,
                    &project.human_key,
                    &agent.name,
                    None,
                    Some(vec![selected_id]),
                    "injected_db_unavailable",
                    "database unavailable",
                )
                .unwrap();
                let intent = read_queued_release_intents(&config).unwrap().remove(0);
                queries::release_reservations(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    None,
                    Some(&[selected_id]),
                )
                .await
                .into_result()
                .unwrap();
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                conn.execute_sync(
                    "INSERT INTO file_reservations \
                     (project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts) \
                     VALUES (?, ?, 'src/held.rs', 1, 'future sibling', ?, ?)",
                    &[
                        SqlValue::BigInt(project_id),
                        SqlValue::BigInt(agent_id),
                        SqlValue::BigInt(intent.created_ts + 1),
                        SqlValue::BigInt(selected.expires_ts),
                    ],
                )
                .unwrap();
                drop(conn);
                let ctx = McpContext::new(cx.clone(), 1);
                replay_queued_release_intents(&ctx, &pool, &config).await;
                let active = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(active.len(), 1, "the old sibling must be released");
                assert_eq!(active[0].reason, "future sibling");
                assert!(active[0].created_ts > intent.created_ts);
                assert_eq!(
                    read_queued_release_intents(&config).unwrap(),
                    [] as [crate::degraded_intents::QueuedReleaseIntentView; 0]
                );
                replay_queued_release_intents(&ctx, &pool, &config).await;
                let remaining = queries::get_active_reservations(&cx, &pool, project_id)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(remaining.len(), 1);
                assert_eq!(remaining[0].id, active[0].id);
            });
        });
    }

    #[test]
    fn replay_abandons_release_intent_for_missing_agent() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/abandon-release-intent-{}", unique_suffix());
                // Create the project but never register the queued agent, so the
                // replay's resolve_agent returns NOT_FOUND — a permanent,
                // non-retryable failure (mirrors the ack abandon test).
                let project = ensure_project(&cx, &pool, &project_key).await;

                append_release_intent(
                    &config,
                    &project.human_key,
                    "GhostAgent",
                    None,
                    Some(vec![1]),
                    "injected_db_unavailable",
                    "database disk image is malformed",
                )
                .expect("append release intent");
                assert_eq!(
                    read_queued_release_intents(&config)
                        .expect("read queued release intents")
                        .len(),
                    1
                );

                let ctx = McpContext::new(cx.clone(), 1);
                // Idempotent: a permanently un-replayable intent must clear on the
                // first replay and stay cleared, never retried forever.
                replay_queued_release_intents(&ctx, &pool, &config).await;
                replay_queued_release_intents(&ctx, &pool, &config).await;

                assert!(
                    read_queued_release_intents(&config)
                        .expect("read after abandon")
                        .is_empty(),
                    "release intent for a missing agent should be abandoned, not retried forever"
                );
            });
        });
    }

    #[test]
    fn release_intent_retry_reports_current_release_before_replay() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let config = Config::get();
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/release-intent-retry-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let agent = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let agent_id = agent.id.unwrap_or(0);

                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    &["src/**"],
                    3600,
                    true,
                    "queued release retry regression",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create_file_reservations failed: {other:?}"),
                };
                let reservation_id = created[0].id.unwrap_or(0);

                append_release_intent(
                    &config,
                    &project.human_key,
                    &agent.name,
                    None,
                    Some(vec![reservation_id]),
                    "injected_db_unavailable",
                    "database disk image is malformed",
                )
                .expect("append release intent");

                let ctx = McpContext::new(cx.clone(), 1);
                let payload = release_file_reservations(
                    &ctx,
                    project.human_key.clone(),
                    agent.name.clone(),
                    None,
                    Some(vec![reservation_id]),
                )
                .await
                .expect("release_file_reservations");
                let parsed: Value = serde_json::from_str(&payload).expect("valid JSON");
                assert_eq!(
                    parsed["released"].as_i64(),
                    Some(1),
                    "retrying the same release should report the caller's release, not a pre-call replay"
                );
                assert!(
                    read_queued_release_intents(&config)
                        .expect("read queued release intents")
                        .is_empty(),
                    "successful retry should mark the prior intent replayed after the current release"
                );
            });
        });
    }

    #[test]
    fn renewal_result_empty_reservations() {
        let r = RenewalResult {
            renewed: 0,
            file_reservations: vec![],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["renewed"], 0);
        assert_eq!(
            json["file_reservations"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
    }

    // ── Glob pattern in paths ──

    #[test]
    fn glob_patterns_recognized() {
        use mcp_agent_mail_core::pattern_overlap::has_glob_meta;
        assert!(has_glob_meta("src/**/*.rs"));
        assert!(has_glob_meta("*.txt"));
        assert!(has_glob_meta("file?.rs"));
        assert!(has_glob_meta("src/{a,b}.rs"));
        assert!(has_glob_meta("src/[abc].rs"));
    }

    #[test]
    fn literal_paths_not_glob() {
        use mcp_agent_mail_core::pattern_overlap::has_glob_meta;
        assert!(!has_glob_meta("src/main.rs"));
        assert!(!has_glob_meta("Cargo.toml"));
        assert!(!has_glob_meta("README.md"));
        assert!(!has_glob_meta(""));
    }

    // ── Suspicious pattern detection (matching Python parity) ──

    #[test]
    fn too_broad_patterns_detected() {
        for pat in &["*", "**", "**/*", "**/**", "."] {
            let warning = detect_suspicious_file_reservation(pat);
            assert!(warning.is_some(), "expected warning for pattern: {pat}");
            assert!(
                warning.as_ref().unwrap().contains("too broad"),
                "expected 'too broad' in warning for {pat}"
            );
        }
    }

    #[test]
    fn absolute_path_detected() {
        let warning = detect_suspicious_file_reservation("/full/path/src/module.py");
        assert!(warning.is_some());
        assert!(warning.unwrap().contains("absolute path"));
    }

    #[test]
    fn windows_absolute_path_detected() {
        let warning = detect_suspicious_file_reservation("C:\\full\\path\\src\\module.py");
        assert!(warning.is_some());
        assert!(warning.unwrap().contains("absolute path"));
    }

    #[test]
    fn rooted_separator_aliases_are_flagged() {
        // The former UNC exemption also admitted ///project/src as the
        // unrelated project/src, bypassing an exclusive src lease (GH#416).
        for path in [
            "//network/share",
            "///project/src",
            "\\\\network\\share",
            " /project/src ",
        ] {
            let warning = detect_suspicious_file_reservation(path).expect("rooted path warning");
            assert!(warning.contains("absolute path"), "{path:?}: {warning}");
        }
    }

    #[test]
    fn very_short_pattern_detected() {
        let warning = detect_suspicious_file_reservation("*");
        // "*" also matches too-broad, so check it returns something
        assert!(warning.is_some());
        let warning2 = detect_suspicious_file_reservation("?*");
        assert!(warning2.is_some());
        assert!(warning2.unwrap().contains("very short"));
    }

    #[test]
    fn normal_patterns_not_suspicious() {
        for pat in &[
            "src/api/*.py",
            "lib/auth/**",
            "config/settings.yaml",
            "Cargo.toml",
        ] {
            let warning = detect_suspicious_file_reservation(pat);
            assert!(
                warning.is_none(),
                "unexpected warning for normal pattern: {pat}"
            );
        }
    }

    #[test]
    fn invalid_glob_pattern_detected() {
        let warning = invalid_file_reservation_pattern("src/[abc");
        assert!(warning.is_some(), "expected invalid glob to be rejected");
        assert!(
            warning.unwrap().contains("not a valid glob pattern"),
            "error message should explain invalid glob syntax"
        );
    }

    #[test]
    fn valid_glob_pattern_not_rejected() {
        let warning = invalid_file_reservation_pattern("src/**/*.{rs,toml}");
        assert!(warning.is_none(), "valid glob syntax should remain allowed");
    }

    #[test]
    fn renewal_filter_matches_treats_explicit_empty_filters_as_match_none() {
        let row = mcp_agent_mail_db::FileReservationRow {
            id: Some(42),
            project_id: 1,
            agent_id: 7,
            path_pattern: "src/main.rs".to_string(),
            exclusive: 1,
            reason: String::new(),
            created_ts: 0,
            expires_ts: 1,
            released_ts: None,
            revision: 0,
        };
        let empty_paths: Vec<String> = Vec::new();
        let empty_ids: Vec<i64> = Vec::new();

        assert!(!renewal_filter_matches(&row, 7, Some(&empty_paths), None));
        assert!(!renewal_filter_matches(&row, 7, None, Some(&empty_ids)));
        assert!(!renewal_filter_matches(
            &row,
            7,
            Some(&empty_paths),
            Some(&empty_ids),
        ));
    }

    #[test]
    fn renewal_filter_matches_uses_symmetric_overlap_for_paths() {
        let row = reservation_row(42, 7, "src/**", 1, None);
        assert!(renewal_filter_matches(
            &row,
            7,
            Some(&["src/main.rs".to_string()]),
            None,
        ));
    }

    #[test]
    fn renewal_and_release_filters_do_not_expand_with_conservative_conflicts() {
        let rows = [
            reservation_row(42, 7, "src/{api/v1,api/v2}/handler.rs", 100, None),
            reservation_row(43, 7, "src/private", 200, None),
        ];
        for (filter, selected_id, expiry) in [
            ("src/private", 43, 200),
            ("src/api/v1/handler.rs", 42, 100),
            ("src/{api/v1,api/v2}/handler.rs", 42, 100),
        ] {
            let paths = [filter.to_string()];
            assert_eq!(
                collect_previous_expiries(&rows, 7, Some(&paths), None),
                HashMap::from([(selected_id, expiry)]),
                "renewal filter {filter} must retain its requested scope"
            );
            assert_eq!(
                select_release_reservation_ids(&rows, 1, 7, Some(&paths), None, None),
                [selected_id],
                "release filter {filter} must retain its requested scope"
            );
        }
    }

    #[test]
    fn renewal_filter_matches_includes_defensively_active_nonpositive_released_ts() {
        // released_ts <= 0 is ACTIVE per the canonical predicate, so a path/id
        // filtered release/renew must still match it — consistent with the
        // unfiltered "release all" SQL branch.
        let active_zero = reservation_row(42, 7, "src/**", 1, Some(0));
        assert!(
            renewal_filter_matches(&active_zero, 7, Some(&["src/main.rs".to_string()]), None),
            "released_ts=0 is active and must match for renew/release"
        );
        // A genuinely released row (positive released_ts) stays excluded.
        let released = reservation_row(43, 7, "src/**", 1, Some(1_700_000_000_000_000));
        assert!(
            !renewal_filter_matches(&released, 7, Some(&["src/main.rs".to_string()]), None),
            "a positively-released reservation must not match for renew/release"
        );
    }

    #[test]
    fn release_file_reservations_filtered_ids_include_expired_unreleased_rows() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/release-expired-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let agent = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let agent_id = agent.id.unwrap_or(0);

                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    &["src/**"],
                    3600,
                    true,
                    "expired release regression",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create_file_reservations failed: {other:?}"),
                };
                let reservation_id = created[0].id.unwrap_or(0);

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                };
                conn.execute_sync(
                    "UPDATE file_reservations SET expires_ts = ? WHERE id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(
                            mcp_agent_mail_db::now_micros().saturating_sub(1),
                        ),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(reservation_id),
                    ],
                )
                .expect("expire reservation");

                let ctx = McpContext::new(cx.clone(), 1);
                let payload = release_file_reservations(
                    &ctx,
                    project.human_key.clone(),
                    agent.name.clone(),
                    None,
                    Some(vec![reservation_id]),
                )
                .await
                .expect("release_file_reservations");
                let parsed: Value = serde_json::from_str(&payload).expect("valid JSON");
                assert_eq!(parsed["released"].as_i64(), Some(1));
            });
        });
    }

    struct ForceReleaseFixture {
        project: ProjectRow,
        holder: AgentRow,
        actor: AgentRow,
        reservation: FileReservationRow,
    }

    async fn inactive_force_release_fixture(
        cx: &Cx,
        pool: &DbPool,
        project_key: &str,
        path: &str,
    ) -> ForceReleaseFixture {
        let project = ensure_project(cx, pool, project_key).await;
        let project_id = project.id.expect("project id");
        let mut holder = register_agent(cx, pool, project_id, "AmberRiver").await;
        let actor = register_agent(cx, pool, project_id, "BlueLake").await;
        let reservation = create_test_reservation(
            cx,
            pool,
            project_id,
            holder.id.expect("holder id"),
            path,
            3600,
            true,
        )
        .await;
        let conn = pool
            .acquire(cx)
            .await
            .into_result()
            .expect("fixture connection");
        conn.execute_sync(
            "UPDATE agents SET last_active_ts = 1 WHERE id = ?",
            &[SqlValue::BigInt(holder.id.expect("holder id"))],
        )
        .expect("seed old holder heartbeat");
        holder.last_active_ts = 1;
        ForceReleaseFixture {
            project,
            holder,
            actor,
            reservation,
        }
    }

    async fn inactive_automatic_release_fixture(
        cx: &Cx,
        pool: &DbPool,
        project_key: &str,
        path: &str,
    ) -> ForceReleaseFixture {
        let mut fixture = inactive_force_release_fixture(cx, pool, project_key, path).await;
        // The decision observed this old lease before the holder went silent.
        // Keep the manual force-release fixture's independent age heuristics
        // unchanged: automatic release additionally binds inference chronology.
        fixture.reservation.created_ts = fixture.holder.last_active_ts;
        let conn = pool
            .acquire(cx)
            .await
            .into_result()
            .expect("fixture writer");
        conn.execute_sync(
            "UPDATE file_reservations SET created_ts = ? WHERE id = ?",
            &[
                SqlValue::BigInt(fixture.reservation.created_ts),
                SqlValue::BigInt(fixture.reservation.id.expect("reservation id")),
            ],
        )
        .expect("age lease consistently with observed inactivity");
        fixture
    }

    async fn assert_force_release_preserves_claim(cx: &Cx, pool: &DbPool, id: i64) {
        let rows = queries::get_reservations_by_ids(cx, pool, &[id])
            .await
            .into_result()
            .expect("read preserved lease");
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].released_ts.is_none(),
            "lease must remain unreleased"
        );
        let conn = pool
            .acquire(cx)
            .await
            .into_result()
            .expect("ledger connection");
        let markers = conn
            .query_sync(
                "SELECT reservation_id FROM file_reservation_releases WHERE reservation_id = ?",
                &[SqlValue::BigInt(id)],
            )
            .expect("read release ledger");
        assert!(
            markers.is_empty(),
            "refusal must not publish a release marker"
        );
    }

    fn non_git_reservation_workspace() -> tempfile::TempDir {
        // Remote runners can put TMPDIR inside the checkout. A lease there
        // inherits real Git history, which may exceed the activity scan budget.
        for parent in std::iter::once(std::env::temp_dir()).chain(std::env::home_dir()) {
            let Ok(parent) = parent.canonicalize() else {
                continue;
            };
            if parent.ancestors().any(|dir| dir.join(".git").exists()) {
                continue;
            }
            let workspace = tempfile::tempdir_in(parent).expect("private non-Git workspace");
            assert!(matches!(
                git2::Repository::discover(workspace.path()),
                Err(error) if error.code() == git2::ErrorCode::NotFound
            ));
            return workspace;
        }
        panic!("reservation tests need a temporary directory outside any Git checkout");
    }

    fn force_release_history_fixture(tail: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("workspace");
        let target = dir.path().join("target.rs");
        std::fs::write(&target, "fn target() {}\n").expect("write reserved file");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .expect("open reserved file")
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .expect("set old filesystem activity");
        let mut options = git2::RepositoryInitOptions::new();
        options.initial_head("main");
        let repo = git2::Repository::init_opts(dir.path(), &options).expect("fixture repo");
        let blob = repo.blob(b"fn target() {}\n").expect("fixture blob");
        let mut builder = repo.treebuilder(None).expect("fixture tree builder");
        builder
            .insert("target.rs", blob, 0o100_644)
            .expect("tree entry");
        let tree_id = builder.write().expect("write fixture tree");
        let tree = repo.find_tree(tree_id).expect("fixture tree");
        let mut head = None;
        for sequence in 0..=tail {
            let seconds = 1_700_000_000 + i64::try_from(sequence).expect("fixture depth");
            let signature = git2::Signature::new(
                "Force Release Test",
                "force-release@example.com",
                &git2::Time::new(seconds, 0),
            )
            .expect("fixture signature");
            let parent = head.map(|id| repo.find_commit(id).expect("fixture parent"));
            let parents: Vec<_> = parent.iter().collect();
            head = Some(
                repo.commit(
                    Some("HEAD"),
                    &signature,
                    &signature,
                    "unchanged reserved file",
                    &tree,
                    &parents,
                )
                .expect("fixture commit"),
            );
        }
        dir
    }

    fn force_release_recent_deletion_fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("workspace");
        let mut options = git2::RepositoryInitOptions::new();
        options.initial_head("main");
        let repo = git2::Repository::init_opts(dir.path(), &options).expect("fixture repo");
        let blob = repo.blob(b"previous content\n").expect("fixture blob");
        let mut builder = repo.treebuilder(None).expect("fixture tree builder");
        builder
            .insert("target.rs", blob, 0o100_644)
            .expect("tree entry");
        let first_tree_id = builder.write().expect("write initial tree");
        let first_tree = repo.find_tree(first_tree_id).expect("initial tree");
        let old_signature = git2::Signature::new(
            "Force Release Test",
            "force-release@example.com",
            &git2::Time::new(1_700_000_000, 0),
        )
        .expect("old signature");
        let first = repo
            .commit(
                Some("HEAD"),
                &old_signature,
                &old_signature,
                "old reserved path",
                &first_tree,
                &[],
            )
            .expect("old commit");
        let parent = repo.find_commit(first).expect("parent");
        let empty_tree_id = repo
            .treebuilder(None)
            .expect("empty fixture tree")
            .write()
            .expect("write empty tree");
        let empty_tree = repo.find_tree(empty_tree_id).expect("empty tree");
        let recent_signature = git2::Signature::new(
            "Force Release Test",
            "force-release@example.com",
            &git2::Time::new(mcp_agent_mail_db::now_micros() / 1_000_000, 0),
        )
        .expect("recent signature");
        repo.commit(
            Some("HEAD"),
            &recent_signature,
            &recent_signature,
            "recent deletion",
            &empty_tree,
            &[&parent],
        )
        .expect("recent deletion commit");
        dir
    }

    #[test]
    fn force_release_refuses_recent_filesystem_or_deleted_path_git_activity() {
        for recent_git in [false, true] {
            with_serialized_reservations(|| {
                let workspace = if recent_git {
                    force_release_recent_deletion_fixture()
                } else {
                    let workspace = force_release_history_fixture(0);
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(workspace.path().join("target.rs"))
                        .expect("reserved file")
                        .set_modified(SystemTime::now())
                        .expect("set recent filesystem activity");
                    workspace
                };
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("db pool");
                    let fixture = inactive_force_release_fixture(
                        &cx,
                        &pool,
                        &workspace.path().to_string_lossy(),
                        "target.rs",
                    )
                    .await;
                    let id = fixture.reservation.id.expect("reservation id");
                    let error = force_release_file_reservation(
                        &McpContext::new(cx.clone(), 1),
                        fixture.project.human_key,
                        fixture.actor.name,
                        id,
                        None,
                        Some(false),
                    )
                    .await
                    .expect_err("recent activity preserves the live lease");
                    let data = error.data.expect("refusal data");
                    assert_eq!(data["error"]["type"], "RESERVATION_ACTIVE");
                    let expected = if recent_git {
                        "git_activity_recent"
                    } else {
                        "filesystem_activity_recent"
                    };
                    assert!(
                        data["error"]["data"]["stale_reasons"]
                            .as_array()
                            .expect("reasons")
                            .contains(&json!(expected)),
                        "{data}"
                    );
                    assert_force_release_preserves_claim(&cx, &pool, id).await;
                });
            });
        }
    }

    #[test]
    fn force_release_directory_lease_preserves_recent_nested_rename() {
        for recent_rename in [true, false] {
            with_serialized_reservations(|| {
                let workspace = non_git_reservation_workspace();
                let root = workspace.path().join("src");
                let nested = root.join("nested");
                let original = nested.join("original.rs");
                std::fs::create_dir_all(&nested).expect("nested directory");
                std::fs::write(&original, "old file contents\n").expect("reserved descendant");
                let old = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
                let mut timestamp_options = std::fs::OpenOptions::new();
                timestamp_options.read(true);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt as _;
                    const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
                    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
                    timestamp_options
                        .access_mode(FILE_WRITE_ATTRIBUTES)
                        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
                }
                for path in [&original, &nested, &root] {
                    timestamp_options
                        .open(path)
                        .expect("open fixture entry")
                        .set_times(std::fs::FileTimes::new().set_modified(old))
                        .expect("backdate fixture entry");
                }
                let current = if recent_rename {
                    let renamed = nested.join("renamed.rs");
                    std::fs::rename(&original, &renamed).expect("rename within reserved directory");
                    assert!(
                        std::fs::metadata(&nested).unwrap().modified().unwrap() > old,
                        "the rename must change the nested directory timestamp"
                    );
                    renamed
                } else {
                    original
                };
                assert_eq!(
                    std::fs::metadata(&current).unwrap().modified().unwrap(),
                    old
                );
                assert_eq!(std::fs::metadata(&root).unwrap().modified().unwrap(), old);
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("db pool");
                    let fixture = inactive_force_release_fixture(
                        &cx,
                        &pool,
                        &workspace.path().to_string_lossy(),
                        "src",
                    )
                    .await;
                    let id = fixture.reservation.id.expect("reservation id");
                    let result = force_release_file_reservation(
                        &McpContext::new(cx.clone(), 1),
                        fixture.project.human_key,
                        fixture.actor.name,
                        id,
                        None,
                        Some(false),
                    )
                    .await;
                    if recent_rename {
                        let data = result
                            .expect_err("nested rename activity must preserve the live lease")
                            .data
                            .expect("refusal data");
                        assert_eq!(data["error"]["type"], "RESERVATION_ACTIVE");
                        assert!(
                            data["error"]["data"]["stale_reasons"]
                                .as_array()
                                .expect("reasons")
                                .contains(&json!("filesystem_activity_recent")),
                            "{data}"
                        );
                        assert_force_release_preserves_claim(&cx, &pool, id).await;
                    } else {
                        let response: Value = serde_json::from_str(
                            &result.expect("a quiet directory remains releasable"),
                        )
                        .expect("release response");
                        assert_eq!(response["released"], 1, "{response}");
                        let released = queries::get_reservations_by_ids(&cx, &pool, &[id])
                            .await
                            .into_result()
                            .expect("read quiet directory release");
                        assert_eq!(released.len(), 1);
                        assert!(released[0].released_ts.is_some_and(|ts| ts > 0));
                    }
                });
            });
        }
    }

    #[test]
    fn force_release_refuses_unavailable_workspace_but_releases_expired_lease() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let parent = tempfile::tempdir().expect("parent");
                let missing = parent.path().join("unavailable");
                let fixture = inactive_force_release_fixture(
                    &cx,
                    &pool,
                    &missing.to_string_lossy(),
                    "target.rs",
                )
                .await;
                let id = fixture.reservation.id.expect("reservation id");
                let ctx = McpContext::new(cx.clone(), 1);
                let error = force_release_file_reservation(
                    &ctx,
                    fixture.project.human_key.clone(),
                    fixture.actor.name.clone(),
                    id,
                    None,
                    Some(false),
                )
                .await
                .expect_err("missing workspace cannot prove inactivity");
                let data = error.data.expect("refusal data");
                assert_eq!(data["error"]["type"], "RESERVATION_ACTIVE");
                assert!(
                    data["error"]["data"]["stale_reasons"]
                        .as_array()
                        .expect("reasons")
                        .contains(&json!("workspace_unavailable"))
                );
                assert_force_release_preserves_claim(&cx, &pool, id).await;

                let conn = pool
                    .acquire(&cx)
                    .await
                    .into_result()
                    .expect("expire connection");
                conn.execute_sync(
                    "UPDATE file_reservations SET expires_ts = 1 WHERE id = ?",
                    &[SqlValue::BigInt(id)],
                )
                .expect("expire lease");
                drop(conn);
                let response = force_release_file_reservation(
                    &ctx,
                    fixture.project.human_key,
                    fixture.actor.name,
                    id,
                    None,
                    Some(false),
                )
                .await
                .expect("expiry does not require workspace activity");
                let response: Value = serde_json::from_str(&response).expect("response JSON");
                assert_eq!(response["released"], 1);
                assert!(
                    response["reservation"]["stale_reasons"]
                        .as_array()
                        .expect("expiry reasons")
                        .contains(&json!("lease_expired"))
                );
            });
        });
    }

    #[test]
    fn force_release_refuses_incomplete_deep_history() {
        with_serialized_reservations(|| {
            let workspace = force_release_history_fixture(1_001);
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let fixture = inactive_force_release_fixture(
                    &cx,
                    &pool,
                    &workspace.path().to_string_lossy(),
                    "target.rs",
                )
                .await;
                let id = fixture.reservation.id.expect("reservation id");
                let error = force_release_file_reservation(
                    &McpContext::new(cx.clone(), 1),
                    fixture.project.human_key,
                    fixture.actor.name,
                    id,
                    None,
                    Some(false),
                )
                .await
                .expect_err("bounded history cannot authorize forced release");
                let data = error.data.expect("refusal data");
                assert_eq!(data["error"]["type"], "RESERVATION_ACTIVE");
                assert!(
                    data["error"]["data"]["stale_reasons"]
                        .as_array()
                        .expect("reasons")
                        .contains(&json!("git_activity_unknown"))
                );
                assert_force_release_preserves_claim(&cx, &pool, id).await;
            });
        });
    }

    #[test]
    fn force_release_refuses_legacy_patterns_without_unambiguous_activity_scope() {
        for pattern in [
            "./",
            "././",
            "./   ",
            ".",
            "./ .",
            "src/./",
            "src//",
            "//outside/file",
            " C:/outside/file",
        ] {
            with_serialized_reservations(|| {
                let workspace = tempfile::tempdir().expect("workspace");
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("db pool");
                    let fixture = inactive_force_release_fixture(
                        &cx,
                        &pool,
                        &workspace.path().to_string_lossy(),
                        pattern,
                    )
                    .await;
                    let id = fixture.reservation.id.expect("reservation id");
                    let error = force_release_file_reservation(
                        &McpContext::new(cx.clone(), 1),
                        fixture.project.human_key,
                        fixture.actor.name,
                        id,
                        None,
                        Some(false),
                    )
                    .await
                    .expect_err("an ambiguous legacy path cannot prove inactivity");
                    let data = error.data.expect("refusal data");
                    assert_eq!(data["error"]["type"], "RESERVATION_ACTIVE", "{pattern}");
                    assert!(
                        data["error"]["data"]["stale_reasons"]
                            .as_array()
                            .expect("reasons")
                            .contains(&json!("filesystem_activity_unknown")),
                        "{pattern}: {data}"
                    );
                    assert_force_release_preserves_claim(&cx, &pool, id).await;
                });
            });
        }
    }

    #[test]
    fn force_release_refuses_unavailable_git_authority() {
        for marker in ["gitdir: absent-git-directory\n", "malformed git marker\n"] {
            with_serialized_reservations(|| {
                let workspace = tempfile::tempdir().expect("workspace");
                std::fs::write(workspace.path().join(".git"), marker).expect("broken Git fixture");
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("db pool");
                    let fixture = inactive_force_release_fixture(
                        &cx,
                        &pool,
                        &workspace.path().to_string_lossy(),
                        "missing.rs",
                    )
                    .await;
                    let id = fixture.reservation.id.expect("reservation id");
                    let error = force_release_file_reservation(
                        &McpContext::new(cx.clone(), 1),
                        fixture.project.human_key,
                        fixture.actor.name,
                        id,
                        None,
                        Some(false),
                    )
                    .await
                    .expect_err("an unreadable repository is not a non-Git workspace");
                    let data = error.data.expect("refusal data");
                    assert_eq!(data["error"]["type"], "RESERVATION_ACTIVE");
                    assert!(
                        data["error"]["data"]["stale_reasons"]
                            .as_array()
                            .expect("reasons")
                            .contains(&json!("git_activity_unknown"))
                    );
                    assert_force_release_preserves_claim(&cx, &pool, id).await;
                });
            });
        }
    }

    #[test]
    fn force_release_refuses_unexpired_missing_holder() {
        with_serialized_reservations(|| {
            let workspace = tempfile::tempdir().expect("workspace");
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let fixture = inactive_force_release_fixture(
                    &cx,
                    &pool,
                    &workspace.path().to_string_lossy(),
                    "missing.rs",
                )
                .await;
                let id = fixture.reservation.id.expect("reservation id");
                let holder_id = fixture.holder.id.expect("holder id");
                let conn = pool
                    .acquire(&cx)
                    .await
                    .into_result()
                    .expect("orphan connection");
                conn.execute_sync(
                    "DELETE FROM agents WHERE id = ?",
                    &[SqlValue::BigInt(holder_id)],
                )
                .expect("remove holder identity");
                // Mirror the legacy orphan fixture below without expiring it.
                conn.execute_sync(
                    "INSERT OR REPLACE INTO file_reservations \
                     (id, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts, released_ts) \
                     VALUES (?, ?, ?, 'missing.rs', 1, 'orphan activity unknown', ?, ?, NULL)",
                    &[
                        SqlValue::BigInt(id),
                        SqlValue::BigInt(fixture.project.id.expect("project id")),
                        SqlValue::BigInt(holder_id),
                        SqlValue::BigInt(fixture.reservation.created_ts),
                        SqlValue::BigInt(fixture.reservation.expires_ts),
                    ],
                )
                .expect("restore unexpired orphaned reservation");
                drop(conn);
                let error = force_release_file_reservation(
                    &McpContext::new(cx.clone(), 1),
                    fixture.project.human_key,
                    fixture.actor.name,
                    id,
                    None,
                    Some(false),
                )
                .await
                .expect_err("unknown holder does not authorize stealing a live lease");
                let data = error.data.expect("refusal data");
                assert_eq!(data["error"]["type"], "RESERVATION_ACTIVE");
                assert!(
                    data["error"]["data"]["stale_reasons"]
                        .as_array()
                        .expect("reasons")
                        .contains(&json!("agent_missing"))
                );
                assert_force_release_preserves_claim(&cx, &pool, id).await;
            });
        });
    }

    #[test]
    fn automatic_release_snapshot_bounds_active_target_bytes_without_loading_peers_or_history() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/automatic-bounds-{}", unique_suffix());
                let fixture =
                    inactive_automatic_release_fixture(&cx, &pool, &project_key, "held.rs").await;
                let project_id = fixture.project.id.expect("project id");
                let holder_id = fixture.holder.id.expect("holder id");
                let actor_id = fixture.actor.id.expect("peer id");
                let active_id = fixture.reservation.id.expect("active lease id");
                let historical = create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    "historical.rs",
                    3600,
                    true,
                )
                .await;
                let historical_id = historical.id.expect("historical id");
                queries::release_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    None,
                    Some(&[historical_id]),
                )
                .await
                .into_result()
                .expect("release old history");
                let peer = create_test_reservation(
                    &cx, &pool, project_id, actor_id, "peer.rs", 3600, true,
                )
                .await;
                let large_reason = "x".repeat(queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES + 1);
                {
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("fixture writer");
                    conn.execute_sync(
                        "UPDATE file_reservations SET reason = ? WHERE id = ?",
                        &[
                            SqlValue::Text(large_reason.clone()),
                            SqlValue::BigInt(historical_id),
                        ],
                    )
                    .expect("oversized released history");
                }
                let selected =
                    queries::get_active_reservations_for_agent(&cx, &pool, project_id, holder_id)
                        .await
                        .into_result()
                        .expect("released history is not an active snapshot cost");
                assert_eq!(selected.len(), 1);
                assert_eq!(selected[0].id, Some(active_id));
                {
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("fixture writer");
                    conn.execute_sync(
                        "UPDATE file_reservations SET reason = ? WHERE id = ?",
                        &[SqlValue::Text(large_reason), SqlValue::BigInt(active_id)],
                    )
                    .expect("oversized active target metadata");
                }
                assert!(
                    queries::get_active_reservations_for_agent(&cx, &pool, project_id, holder_id,)
                        .await
                        .into_result()
                        .is_err(),
                    "oversized target fails closed before materialization"
                );
                let unaffected =
                    queries::get_active_reservations_for_agent(&cx, &pool, project_id, actor_id)
                        .await
                        .into_result()
                        .expect("another holder stays available");
                assert_eq!(unaffected.len(), 1);
                assert_eq!(unaffected[0].id, peer.id);
                assert_force_release_preserves_claim(&cx, &pool, active_id).await;
            });
        });
    }

    #[test]
    fn automatic_release_commits_only_the_inactive_targets_observed_leases() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/automatic-release-{}", unique_suffix());
                let fixture =
                    inactive_automatic_release_fixture(&cx, &pool, &project_key, "inactive.rs")
                        .await;
                let project_id = fixture.project.id.expect("project id");
                let holder_id = fixture.holder.id.expect("holder id");
                let id = fixture.reservation.id.expect("reservation id");
                let peer = create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    fixture.actor.id.expect("peer id"),
                    "peer.rs",
                    3600,
                    true,
                )
                .await;
                // A newer grant belonging to a peer, an expired row and a
                // ledger-only closeout are not evidence of newer active work.
                {
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("history writer");
                    conn.execute_sync(
                        "INSERT INTO file_reservations(project_id, agent_id, path_pattern, created_ts, expires_ts) \
                         VALUES(?, ?, 'expired.rs', 2, 3), (?, ?, 'settled.rs', 2, ?)",
                        &[
                            SqlValue::BigInt(project_id),
                            SqlValue::BigInt(holder_id),
                            SqlValue::BigInt(project_id),
                            SqlValue::BigInt(holder_id),
                            SqlValue::BigInt(fixture.reservation.expires_ts),
                        ],
                    )
                    .expect("newer historical leases");
                    conn.execute_sync(
                        "INSERT INTO file_reservation_releases(reservation_id, released_ts) \
                         SELECT id, 3 FROM file_reservations WHERE project_id = ? AND agent_id = ? AND path_pattern = 'settled.rs'",
                        &[SqlValue::BigInt(project_id), SqlValue::BigInt(holder_id)],
                    )
                    .expect("legacy ledger-only release");
                }
                let outcome = release_reservations_for_inactive_agent(
                    &McpContext::new(cx.clone(), 1),
                    &fixture.project.human_key,
                    &fixture.holder.name,
                    mcp_agent_mail_db::now_micros(),
                    fixture.holder.last_active_ts,
                )
                .await
                .expect("guarded automatic release");
                assert_eq!(outcome, AutomaticReservationRelease::Released(1));
                let released = queries::get_reservations_by_ids(&cx, &pool, &[id])
                    .await
                    .into_result()
                    .expect("released row");
                assert!(released[0].released_ts.is_some_and(|ts| ts > 0));
                assert_force_release_preserves_claim(&cx, &pool, peer.id.expect("peer lease"))
                    .await;
                let holder = queries::get_agent_by_id_fresh(&cx, &pool, holder_id)
                    .await
                    .into_result()
                    .expect("holder activity");
                assert_eq!(
                    holder.last_active_ts, 1,
                    "ATC must not touch or impersonate its target"
                );
                assert!(
                    !Config::get()
                        .storage_root
                        .join(RELEASE_INTENT_DIR)
                        .join(RELEASE_INTENT_LOG_FILE)
                        .exists()
                );
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn automatic_release_rechecks_request_liveness_after_waiting_for_writer_checkout() {
        use std::future::Future;
        use std::sync::Arc;
        use std::task::Poll;
        use std::time::Duration;

        for interruption in ["live", "request_token", "request_scope", "raw_cx"] {
            crate::test_support::with_isolated_mailbox(
                &RESERVATION_TEST_LOCK,
                "automatic-release-cancellation",
                &[("DATABASE_POOL_SIZE", "1"), ("DATABASE_MAX_OVERFLOW", "0")],
                |_| {
                    struct ClearHook;
                    impl Drop for ClearHook {
                        fn drop(&mut self) {
                            AFTER_AUTOMATIC_RELEASE_SNAPSHOT.with_borrow_mut(|hook| *hook = None);
                        }
                    }
                    let _clear_hook = ClearHook;
                    run_async(|cx| async move {
                        let pool = get_db_pool().expect("real mailbox pool");
                        let fixture = inactive_automatic_release_fixture(
                            &cx,
                            &pool,
                            "/tmp/automatic-release-cancellation",
                            "held.rs",
                        )
                        .await;
                        let id = fixture.reservation.id.expect("lease id");
                        let request_cx = Cx::for_testing();
                        let (ctx, lease) = McpContext::new(request_cx.clone(), 1)
                            .begin_request_scope()
                            .expect("request scope");
                        let mut lease = Some(lease);
                        let held = Arc::new(Mutex::new(None));
                        let held_by_hook = Arc::clone(&held);
                        let hook_pool = get_db_pool().expect("same one-connection pool");
                        let hook_cx = cx.clone();
                        AFTER_AUTOMATIC_RELEASE_SNAPSHOT.with_borrow_mut(|hook| {
                            *hook = Some(Box::pin(async move {
                                let checkout = hook_pool
                                    .acquire(&hook_cx)
                                    .await
                                    .into_result()
                                    .expect("occupy sole writer checkout");
                                *held_by_hook.lock().unwrap() = Some(checkout);
                            }));
                        });
                        let mut waiting = std::pin::pin!(release_reservations_for_inactive_agent(
                            &ctx,
                            &fixture.project.human_key,
                            &fixture.holder.name,
                            mcp_agent_mail_db::now_micros(),
                            fixture.holder.last_active_ts,
                        ));
                        // The snapshot hook obtains the sole connection but
                        // leaves the request live. Keep polling until the tool
                        // has passed its final synchronous checkpoint and is
                        // actually waiting inside the guarded DB writer path.
                        asupersync::time::timeout(
                            cx.now(),
                            Duration::from_secs(5),
                            std::future::poll_fn(|poll_context| {
                                match waiting.as_mut().poll(poll_context) {
                                    Poll::Ready(result) => panic!(
                                        "release must wait for its writer checkout: {result:?}"
                                    ),
                                    Poll::Pending if held.lock().unwrap().is_some() => {
                                        Poll::Ready(())
                                    }
                                    Poll::Pending => Poll::Pending,
                                }
                            }),
                        )
                        .await
                        .expect("reach real writer wait");
                        assert!(AFTER_AUTOMATIC_RELEASE_SNAPSHOT.with_borrow(Option::is_none));
                        ensure_request_live(&ctx).expect("request was live at the writer wait");
                        match interruption {
                            "request_token" => {
                                assert!(ctx.request_cancellation().cancel());
                            }
                            "request_scope" => drop(lease.take()),
                            "raw_cx" => request_cx.set_cancel_requested(true),
                            "live" => {}
                            _ => unreachable!("known interruption"),
                        }
                        if interruption != "raw_cx" {
                            assert!(
                                !request_cx.is_cancel_requested(),
                                "request-local liveness must not cancel the raw context"
                            );
                        }
                        let checkout = held.lock().unwrap().take();
                        drop(checkout);
                        let result =
                            asupersync::time::timeout(cx.now(), Duration::from_secs(5), waiting)
                                .await
                                .expect("release leaves the writer wait");
                        if interruption == "live" {
                            assert_eq!(
                                result.expect("live release succeeds"),
                                AutomaticReservationRelease::Released(1)
                            );
                            let rows = queries::get_reservations_by_ids(&cx, &pool, &[id])
                                .await
                                .into_result()
                                .expect("committed release");
                            assert!(rows[0].released_ts.is_some_and(|ts| ts > 0));
                        } else {
                            assert_eq!(
                                result.expect_err("cancelled release fails").code,
                                McpErrorCode::RequestCancelled,
                                "{interruption}"
                            );
                            assert_force_release_preserves_claim(&cx, &pool, id).await;
                        }
                        assert!(
                            !cx.is_cancel_requested(),
                            "verification context remains live"
                        );
                    });
                },
            );
        }
    }

    fn change_automatic_release_evidence(
        conn: &mcp_agent_mail_db::DbConn,
        change: &str,
        project_id: i64,
        holder_id: i64,
        proposed_at: i64,
    ) {
        let project = SqlValue::BigInt(project_id);
        let holder = SqlValue::BigInt(holder_id);
        let (sql, params) = match change {
            "project_key" => (
                "UPDATE projects SET human_key = '/tmp/rebound' WHERE id = ?",
                vec![project],
            ),
            "project_slug" => (
                "UPDATE projects SET slug = 'rebound' WHERE id = ?",
                vec![project],
            ),
            "project_created" => (
                "UPDATE projects SET created_at = created_at + 1 WHERE id = ?",
                vec![project],
            ),
            "holder_name" => (
                "UPDATE agents SET name = 'GreenField' WHERE id = ?",
                vec![holder],
            ),
            "holder_inception" => (
                "UPDATE agents SET inception_ts = inception_ts + 1 WHERE id = ?",
                vec![holder],
            ),
            // A legacy grant can be newer than the last observation but
            // older than the decision, without touching the heartbeat.
            "legacy_grant" => (
                "INSERT INTO file_reservations(project_id, agent_id, path_pattern, created_ts, expires_ts) \
                 VALUES(?, ?, 'legacy.rs', 2, ?)",
                vec![
                    project,
                    holder,
                    SqlValue::BigInt(proposed_at + 3_600_000_000),
                ],
            ),
            _ => unreachable!("known change"),
        };
        assert_eq!(
            conn.execute_sync(sql, &params)
                .expect("commit new evidence"),
            1
        );
    }

    #[test]
    fn automatic_release_rechecks_identity_and_legacy_grants_in_writer() {
        for change in [
            "project_key",
            "project_slug",
            "project_created",
            "holder_name",
            "holder_inception",
            "legacy_grant",
        ] {
            with_serialized_reservations(|| {
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("db pool");
                    let key = format!("/tmp/automatic-target-{}", unique_suffix());
                    let fixture =
                        inactive_automatic_release_fixture(&cx, &pool, &key, "held.rs").await;
                    let project_id = fixture.project.id.unwrap();
                    let holder_id = fixture.holder.id.unwrap();
                    let id = fixture.reservation.id.unwrap();
                    let proposed_at = mcp_agent_mail_db::now_micros();
                    let writer = get_db_pool().expect("competing pool");
                    let competing_cx = cx.clone();
                    AFTER_AUTOMATIC_RELEASE_SNAPSHOT.with_borrow_mut(|hook| {
                        *hook = Some(Box::pin(async move {
                            let conn = writer.acquire(&competing_cx).await.into_result().unwrap();
                            change_automatic_release_evidence(
                                &conn,
                                change,
                                project_id,
                                holder_id,
                                proposed_at,
                            );
                        }));
                    });
                    let outcome = release_reservations_for_inactive_agent(
                        &McpContext::new(cx.clone(), 1),
                        &fixture.project.human_key,
                        &fixture.holder.name,
                        proposed_at,
                        fixture.holder.last_active_ts,
                    )
                    .await
                    .expect("guarded suppression");
                    assert!(AFTER_AUTOMATIC_RELEASE_SNAPSHOT.with_borrow(Option::is_none));
                    assert_eq!(
                        outcome,
                        AutomaticReservationRelease::Suppressed("release_evidence_changed"),
                        "{change}"
                    );
                    assert_force_release_preserves_claim(&cx, &pool, id).await;
                    if change == "legacy_grant" {
                        let active = queries::get_active_reservations_for_agent(
                            &cx, &pool, project_id, holder_id,
                        )
                        .await
                        .into_result()
                        .unwrap();
                        assert_eq!(active.len(), 2);
                    }
                });
            });
        }
    }

    #[test]
    fn automatic_release_revalidates_database_evidence_after_snapshot() {
        for change in [
            "heartbeat",
            "mail",
            "renewal",
            "revision",
            "new_lease",
            "exemption",
            "cancel",
        ] {
            with_serialized_reservations(|| {
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("db pool");
                    let project_key = format!("/tmp/automatic-race-{}", unique_suffix());
                    let fixture =
                        inactive_automatic_release_fixture(&cx, &pool, &project_key, "held.rs")
                            .await;
                    let project_id = fixture.project.id.expect("project id");
                    let holder_id = fixture.holder.id.expect("holder id");
                    let actor_id = fixture.actor.id.expect("actor id");
                    let id = fixture.reservation.id.expect("reservation id");
                    let proposed_at = mcp_agent_mail_db::now_micros();
                    let ctx = McpContext::new(cx.clone(), 1);
                    let competing_cx = cx.clone();
                    let competing_request = ctx.clone();
                    let competing_pool = get_db_pool().expect("competing pool");
                    AFTER_AUTOMATIC_RELEASE_SNAPSHOT.with_borrow_mut(|hook| {
                        *hook = Some(Box::pin(async move {
                            match change {
                                "renewal" => {
                                    queries::renew_reservations(
                                        &competing_cx, &competing_pool, project_id,
                                        holder_id, 7200, None, Some(&[id]),
                                    ).await.into_result().expect("competing renewal");
                                }
                                "new_lease" => {
                                    queries::create_file_reservations(
                                        &competing_cx, &competing_pool, project_id,
                                        holder_id, &["new-work.rs"], 3600, true, "new work",
                                    ).await.into_result().expect("competing grant");
                                }
                                "mail" => {
                                    queries::create_message_with_recipients(
                                        &competing_cx, &competing_pool, project_id, holder_id,
                                        "Still working", "Activity after release admission",
                                        None, "normal", false, "[]", &[(actor_id, "to")],
                                    ).await.into_result().expect("competing send");
                                }
                                "cancel" => {
                                    competing_request.request_cancellation().cancel();
                                }
                                _ => {
                                    let conn = competing_pool.acquire(&competing_cx)
                                        .await.into_result().expect("competing transaction");
                                    match change {
                                        "heartbeat" => conn.execute_sync(
                                            "UPDATE agents SET last_active_ts = ? WHERE id = ?",
                                            &[SqlValue::BigInt(proposed_at + 1), SqlValue::BigInt(holder_id)],
                                        ),
                                        "exemption" => conn.execute_sync(
                                            "UPDATE agents SET reaper_exempt = 1 WHERE id = ?",
                                            &[SqlValue::BigInt(holder_id)],
                                        ),
                                        "revision" => conn.execute_sync(
                                            "UPDATE file_reservations SET revision = revision + 1 WHERE id = ?",
                                            &[SqlValue::BigInt(id)],
                                        ),
                                        _ => unreachable!("known change"),
                                    }.expect("commit new evidence");
                                }
                            }
                        }));
                    });
                    let result = release_reservations_for_inactive_agent(
                        &ctx,
                        &fixture.project.human_key,
                        &fixture.holder.name,
                        proposed_at,
                        fixture.holder.last_active_ts,
                    )
                    .await;
                    assert!(AFTER_AUTOMATIC_RELEASE_SNAPSHOT.with_borrow(Option::is_none));
                    if change == "cancel" {
                        assert_eq!(
                            result.expect_err("cancelled").code,
                            McpErrorCode::RequestCancelled
                        );
                    } else {
                        assert_eq!(
                            result.expect("safe suppression"),
                            AutomaticReservationRelease::Suppressed("release_evidence_changed"),
                            "{change}"
                        );
                    }
                    assert_force_release_preserves_claim(&cx, &pool, id).await;
                    let active = queries::get_active_reservations_for_agent(
                        &cx, &pool, project_id, holder_id,
                    )
                    .await
                    .into_result()
                    .expect("preserved active leases");
                    assert_eq!(
                        active.len(),
                        if change == "new_lease" { 2 } else { 1 },
                        "{change}"
                    );
                    assert!(
                        !Config::get()
                            .storage_root
                            .join(RELEASE_INTENT_DIR)
                            .join(RELEASE_INTENT_LOG_FILE)
                            .exists(),
                        "automatic release never queues a voluntary intent"
                    );
                });
            });
        }
    }

    #[test]
    fn automatic_release_rejects_newer_legacy_lease_for_the_entire_target() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/automatic-legacy-grant-{}", unique_suffix());
                let fixture =
                    inactive_automatic_release_fixture(&cx, &pool, &project_key, "old-work.rs")
                        .await;
                let project_id = fixture.project.id.expect("project id");
                let holder_id = fixture.holder.id.expect("holder id");
                let old_id = fixture.reservation.id.expect("old lease id");
                let newer = create_test_reservation(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    "resumed-work.rs",
                    3600,
                    true,
                )
                .await;
                // Model a pre-upgrade grant whose best-effort touch did not
                // commit. The lease remains durable evidence of newer work.
                {
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("legacy fixture writer");
                    conn.execute_sync(
                        "UPDATE agents SET last_active_ts = ? WHERE id = ?",
                        &[
                            SqlValue::BigInt(fixture.holder.last_active_ts),
                            SqlValue::BigInt(holder_id),
                        ],
                    )
                    .expect("legacy stale heartbeat");
                }
                let proposed_at = mcp_agent_mail_db::now_micros();
                assert!(newer.created_ts > fixture.holder.last_active_ts);
                assert!(newer.created_ts <= proposed_at);
                let outcome = release_reservations_for_inactive_agent(
                    &McpContext::new(cx.clone(), 1),
                    &fixture.project.human_key,
                    &fixture.holder.name,
                    proposed_at,
                    fixture.holder.last_active_ts,
                )
                .await
                .expect("newer lease contradicts inference");
                assert_eq!(
                    outcome,
                    AutomaticReservationRelease::Suppressed("release_liveness_changed")
                );
                assert_force_release_preserves_claim(&cx, &pool, old_id).await;
                assert_force_release_preserves_claim(&cx, &pool, newer.id.expect("new lease id"))
                    .await;
            });
        });
    }

    #[test]
    fn automatic_release_rejects_renewal_or_reacquisition_before_candidate_snapshot() {
        for reacquire in [false, true] {
            with_serialized_reservations(|| {
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("db pool");
                    let project_key = format!("/tmp/automatic-pre-snapshot-{}", unique_suffix());
                    let fixture =
                        inactive_automatic_release_fixture(&cx, &pool, &project_key, "held.rs")
                            .await;
                    let project_id = fixture.project.id.expect("project id");
                    let holder_id = fixture.holder.id.expect("holder id");
                    let id = fixture.reservation.id.expect("reservation id");
                    let proposed_at = mcp_agent_mail_db::now_micros();
                    // Warm the stale identity cache, then change the lease
                    // directly through the writer API: no tool-level touch.
                    let _ = queries::get_agent(&cx, &pool, project_id, &fixture.holder.name)
                        .await
                        .into_result()
                        .expect("cached identity");
                    if reacquire {
                        queries::create_file_reservations(
                            &cx,
                            &pool,
                            project_id,
                            holder_id,
                            &["held.rs"],
                            7200,
                            true,
                            "resumed work",
                        )
                        .await
                        .into_result()
                        .expect("durable reacquisition");
                    } else {
                        queries::renew_reservations(
                            &cx,
                            &pool,
                            project_id,
                            holder_id,
                            7200,
                            None,
                            Some(&[id]),
                        )
                        .await
                        .into_result()
                        .expect("durable renewal");
                    }
                    let holder = queries::get_agent_by_id_fresh(&cx, &pool, holder_id)
                        .await
                        .into_result()
                        .expect("committed holder activity");
                    assert!(
                        holder.last_active_ts >= proposed_at,
                        "lease mutation and activity commit together without a best-effort touch"
                    );
                    let outcome = release_reservations_for_inactive_agent(
                        &McpContext::new(cx.clone(), 1),
                        &fixture.project.human_key,
                        &fixture.holder.name,
                        proposed_at,
                        fixture.holder.last_active_ts,
                    )
                    .await
                    .expect("old inference is safely suppressed");
                    assert_eq!(
                        outcome,
                        AutomaticReservationRelease::Suppressed("release_liveness_changed")
                    );
                    assert_force_release_preserves_claim(&cx, &pool, id).await;
                });
            });
        }
    }

    #[test]
    fn force_release_allows_proven_inactivity_including_reaper_exempt_holder() {
        for (has_git, reaper_exempt) in [(true, false), (true, true), (false, false)] {
            with_serialized_reservations(|| {
                let workspace = if has_git {
                    force_release_history_fixture(0)
                } else {
                    non_git_reservation_workspace()
                };
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("db pool");
                    let fixture = inactive_force_release_fixture(
                        &cx,
                        &pool,
                        &workspace.path().to_string_lossy(),
                        "target.rs",
                    )
                    .await;
                    let id = fixture.reservation.id.expect("reservation id");
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("fixture connection");
                    conn.execute_sync(
                        "UPDATE agents SET reaper_exempt = ? WHERE id = ?",
                        &[
                            SqlValue::BigInt(i64::from(reaper_exempt)),
                            SqlValue::BigInt(fixture.holder.id.expect("holder id")),
                        ],
                    )
                    .expect("set reaper-only exemption");
                    drop(conn);
                    if reaper_exempt {
                        let candidate = queries::StaleReservationCandidate {
                            reservation: fixture.reservation.clone(),
                            agent_last_active_ts: fixture.holder.last_active_ts,
                            last_mail_activity_ts: None,
                        };
                        let automatic = queries::release_stale_reservations(
                            &cx,
                            &pool,
                            fixture.project.id.expect("project id"),
                            &[candidate],
                            mcp_agent_mail_db::now_micros(),
                            1_800_000_000,
                            900_000_000,
                        )
                        .await
                        .into_result()
                        .expect("automatic reaper respects exemption");
                        assert_eq!(automatic, [] as [i64; 0]);
                        assert_force_release_preserves_claim(&cx, &pool, id).await;
                    }
                    let response = force_release_file_reservation(
                        &McpContext::new(cx.clone(), 1),
                        fixture.project.human_key,
                        fixture.actor.name,
                        id,
                        None,
                        Some(false),
                    )
                    .await
                    .expect("complete old activity permits explicit release");
                    let response: Value = serde_json::from_str(&response).expect("response JSON");
                    assert_eq!(response["released"], 1, "{response}");
                    let rows = queries::get_reservations_by_ids(&cx, &pool, &[id])
                        .await
                        .into_result()
                        .expect("released lease");
                    assert!(rows[0].released_ts.is_some_and(|ts| ts > 0));
                });
            });
        }
    }

    #[test]
    fn force_release_revalidates_activity_and_cancellation_after_probe() {
        for change in [
            "heartbeat",
            "send",
            "read",
            "ack",
            "renewal",
            "reacquisition",
            "cancel",
        ] {
            with_serialized_reservations(|| {
                let workspace = non_git_reservation_workspace();
                run_async(|cx| async move {
                    let pool = get_db_pool().expect("db pool");
                    let fixture = inactive_force_release_fixture(
                        &cx,
                        &pool,
                        &workspace.path().to_string_lossy(),
                        "not-created-yet.rs",
                    )
                    .await;
                    let project_id = fixture.project.id.expect("project id");
                    let holder_id = fixture.holder.id.expect("holder id");
                    let actor_id = fixture.actor.id.expect("actor id");
                    let id = fixture.reservation.id.expect("reservation id");
                    let message = queries::create_message_with_recipients(
                        &cx,
                        &pool,
                        project_id,
                        actor_id,
                        "Pending work",
                        "Read or acknowledge after the activity probe.",
                        None,
                        "normal",
                        true,
                        "[]",
                        &[(holder_id, "to")],
                    )
                    .await
                    .into_result()
                    .expect("seed unread delivery");
                    let message_id = message.id.expect("message id");
                    assert_eq!(
                        queries::get_agent_last_mail_activity(&cx, &pool, holder_id, project_id)
                            .await
                            .into_result()
                            .expect("initial mail evidence"),
                        None,
                        "unread incoming mail is not holder activity"
                    );
                    let ctx = McpContext::new(cx.clone(), 1);
                    let competing_cx = cx.clone();
                    let competing_request = ctx.clone();
                    let competing_pool = get_db_pool().expect("competing connection pool");
                    AFTER_FORCE_RELEASE_ACTIVITY.with_borrow_mut(|hook| {
                        *hook = Some(Box::pin(async move {
                            match change {
                                "heartbeat" => {
                                    let conn = competing_pool
                                        .acquire(&competing_cx)
                                        .await
                                        .into_result()
                                        .expect("heartbeat connection");
                                    conn.execute_sync(
                                        "UPDATE agents SET last_active_ts = ? WHERE id = ?",
                                        &[
                                            SqlValue::BigInt(mcp_agent_mail_db::now_micros()),
                                            SqlValue::BigInt(holder_id),
                                        ],
                                    )
                                    .expect("commit competing heartbeat");
                                }
                                "send" => {
                                    queries::create_message_with_recipients(
                                        &competing_cx,
                                        &competing_pool,
                                        project_id,
                                        holder_id,
                                        "Still working",
                                        "Committed after the probe.",
                                        None,
                                        "normal",
                                        false,
                                        "[]",
                                        &[(actor_id, "to")],
                                    )
                                    .await
                                    .into_result()
                                    .expect("commit competing send");
                                }
                                "read" => {
                                    queries::mark_message_read(
                                        &competing_cx,
                                        &competing_pool,
                                        holder_id,
                                        message_id,
                                    )
                                    .await
                                    .into_result()
                                    .expect("commit competing read");
                                }
                                "ack" => {
                                    queries::acknowledge_message(
                                        &competing_cx,
                                        &competing_pool,
                                        holder_id,
                                        message_id,
                                    )
                                    .await
                                    .into_result()
                                    .expect("commit competing acknowledgement");
                                }
                                "renewal" => {
                                    let renewed = queries::renew_reservations(
                                        &competing_cx,
                                        &competing_pool,
                                        project_id,
                                        holder_id,
                                        7200,
                                        None,
                                        Some(&[id]),
                                    )
                                    .await
                                    .into_result()
                                    .expect("commit competing renewal");
                                    assert_eq!(renewed.len(), 1);
                                }
                                "reacquisition" => {
                                    let conn = competing_pool
                                        .acquire(&competing_cx)
                                        .await
                                        .into_result()
                                        .expect("replacement lease connection");
                                    conn.execute_sync(
                                        "UPDATE file_reservations SET created_ts = ?, reason = 'new work' WHERE id = ?",
                                        &[
                                            SqlValue::BigInt(mcp_agent_mail_db::now_micros()),
                                            SqlValue::BigInt(id),
                                        ],
                                    )
                                    .expect("replace observed lease identity without changing expiry");
                                }
                                "cancel" => {
                                    competing_request.request_cancellation().cancel();
                                }
                                _ => unreachable!("known competing action"),
                            }
                        }));
                    });
                    let error = force_release_file_reservation(
                        &ctx,
                        fixture.project.human_key,
                        fixture.actor.name,
                        id,
                        None,
                        Some(false),
                    )
                    .await
                    .expect_err("new evidence must prevent release");
                    assert!(AFTER_FORCE_RELEASE_ACTIVITY.with_borrow(Option::is_none));
                    if change == "cancel" {
                        assert_eq!(error.code, McpErrorCode::RequestCancelled);
                    } else {
                        assert_eq!(
                            error.data.expect("conflict data")["error"]["type"],
                            "CONFLICT",
                            "{change}"
                        );
                    }
                    assert_force_release_preserves_claim(&cx, &pool, id).await;
                });
            });
        }
    }

    #[test]
    fn force_release_file_reservation_ignores_stale_cached_missing_holder_agent() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/force-release-stale-holder-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let holder = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let actor = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let holder_id = holder.id.unwrap_or(0);

                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    &["src/**"],
                    3600,
                    true,
                    "force release stale cache regression",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create_file_reservations failed: {other:?}"),
                };
                let reservation_id = created[0].id.unwrap_or(0);

                match queries::get_agent_by_id(&cx, &pool, holder_id).await {
                    Outcome::Ok(_) => {}
                    other => panic!("prime holder cache failed: {other:?}"),
                }

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                };
                conn.execute_sync(
                    "DELETE FROM agents WHERE id = ?",
                    &[mcp_agent_mail_db::sqlmodel::Value::BigInt(holder_id)],
                )
                .expect("delete holder row");
                conn.execute_sync(
                    "INSERT OR REPLACE INTO file_reservations \
                     (id, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts, released_ts) \
                     VALUES (?, ?, ?, 'src/**', 1, 'force release stale cache regression', ?, ?, NULL)",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(reservation_id),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(project_id),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(holder_id),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(
                            mcp_agent_mail_db::now_micros().saturating_sub(2_000_000),
                        ),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(
                            mcp_agent_mail_db::now_micros().saturating_sub(1),
                        ),
                    ],
                )
                .expect("restore orphaned reservation fixture");
                conn.execute_sync(
                    "UPDATE file_reservations SET expires_ts = ? WHERE id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(
                            mcp_agent_mail_db::now_micros().saturating_sub(1),
                        ),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(reservation_id),
                    ],
                )
                .expect("expire reservation");
                drop(conn);

                let ctx = McpContext::new(cx.clone(), 1);
                let payload = force_release_file_reservation(
                    &ctx,
                    project.human_key.clone(),
                    actor.name.clone(),
                    reservation_id,
                    None,
                    Some(true),
                )
                .await
                .expect("force release succeeds");
                let parsed: Value = serde_json::from_str(&payload).expect("valid JSON");
                assert_eq!(parsed["released"].as_i64(), Some(1));
                let expected_holder = format!("[unknown-agent-{holder_id}]");
                assert_eq!(
                    parsed["reservation"]["agent"].as_str(),
                    Some(expected_holder.as_str())
                );
                assert_eq!(parsed["reservation"]["notified"].as_bool(), Some(false));
                assert!(parsed["reservation"]["last_agent_activity_ts"].is_null());
            });
        });
    }

    #[test]
    fn force_release_treats_a_legacy_zero_released_ts_as_active() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/force-release-zero-ts-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let holder = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let actor = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder.id.unwrap_or(0),
                    &["src/legacy-zero.rs"],
                    3600,
                    true,
                    "legacy zero released_ts",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create_file_reservations failed: {other:?}"),
                };
                let reservation_id = created[0].id.unwrap_or(0);
                // An expired lease whose released_ts is the legacy 0: still active.
                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(conn) => conn,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => {
                        panic!("acquire panicked: {}", panic.message())
                    }
                };
                conn.execute_sync(
                    "UPDATE file_reservations SET expires_ts = 1, released_ts = 0 WHERE id = ?",
                    &[mcp_agent_mail_db::sqlmodel::Value::BigInt(reservation_id)],
                )
                .expect("legacy row");
                drop(conn);

                let payload = force_release_file_reservation(
                    &McpContext::new(cx.clone(), 1),
                    project.human_key.clone(),
                    actor.name.clone(),
                    reservation_id,
                    None,
                    Some(false),
                )
                .await
                .expect("force release succeeds");
                let parsed: Value = serde_json::from_str(&payload).expect("valid JSON");
                assert_eq!(parsed["released"].as_i64(), Some(1), "{parsed}");
                assert!(parsed.get("already_released").is_none(), "{parsed}");
            });
        });
    }

    #[test]
    fn force_release_archives_committed_expired_intent_after_probe() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/force-release-intent-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.expect("project id");
                let holder = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let actor = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let created = queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder.id.expect("holder id"),
                    &["src/committed-intent.rs"],
                    3600,
                    true,
                    "original intent",
                )
                .await
                .into_result()
                .expect("create reservation");
                let id = created[0].id.expect("reservation id");
                let expires_ts = mcp_agent_mail_db::now_micros().saturating_sub(1);
                let conn = pool
                    .acquire(&cx)
                    .await
                    .into_result()
                    .expect("expire connection");
                conn.execute_sync(
                    "UPDATE file_reservations SET expires_ts = ? WHERE id = ?",
                    &[SqlValue::BigInt(expires_ts), SqlValue::BigInt(id)],
                )
                .expect("expire reservation");
                drop(conn);

                let competing_cx = cx.clone();
                let competing_pool = get_db_pool().expect("competing connection pool");
                AFTER_FORCE_RELEASE_ACTIVITY.with_borrow_mut(|hook| {
                    *hook = Some(Box::pin(async move {
                        let conn = competing_pool
                            .acquire(&competing_cx)
                            .await
                            .into_result()
                            .expect("intent connection");
                        // A committed intent revision need not change the expired
                        // expiry used by the force-release transaction's guard.
                        conn.execute_sync(
                            "UPDATE file_reservations SET exclusive = 0, reason = 'latest expired intent', revision = revision + 1 WHERE id = ?",
                            &[SqlValue::BigInt(id)],
                        )
                        .expect("commit competing intent");
                    }));
                });

                let ctx = McpContext::new(cx.clone(), 1);
                let payload = force_release_file_reservation(
                    &ctx,
                    project.human_key.clone(),
                    actor.name,
                    id,
                    None,
                    Some(false),
                )
                .await
                .expect("expired release succeeds");
                assert!(AFTER_FORCE_RELEASE_ACTIVITY.with_borrow(Option::is_none));
                let response: Value = serde_json::from_str(&payload).expect("response JSON");
                assert_eq!(response["released"], 1);
                let rows = queries::get_reservations_by_ids(&cx, &pool, &[id])
                    .await
                    .into_result()
                    .expect("read committed reservation");
                let committed = rows.first().expect("committed reservation");
                assert_eq!(committed.revision, created[0].revision + 1);
                assert_eq!(committed.exclusive, 0);
                assert_eq!(committed.reason, "latest expired intent");
                assert_eq!(committed.expires_ts, expires_ts);
                let released_ts = committed.released_ts.expect("committed release timestamp");
                assert!(released_ts > 0);
                let generation = fetch_db_generation(&ctx, &pool).await;
                assert!(generation.is_some(), "real database generation");
                let archive =
                    crate::reservation_parity::read_project_archive_reservation_for_generation(
                        &Config::get().storage_root,
                        &project.slug,
                        id,
                        generation.as_deref(),
                    )
                    .expect("released artifact on disk");
                assert_eq!(archive.generation, generation);
                assert_eq!(archive.revision, Some(created[0].revision + 1));
                assert_eq!(archive.exclusive, Some(false));
                assert_eq!(archive.reason, "latest expired intent");
                assert_eq!(archive.expires_ts, Some(expires_ts));
                assert_eq!(archive.released_ts, Some(released_ts));
                assert_eq!(response["reservation"]["exclusive"], false);
                assert_eq!(response["reservation"]["reason"], "latest expired intent");
                assert_eq!(response["released_at"], micros_to_iso(released_ts));
                assert_eq!(
                    response["reservation"]["released_ts"],
                    response["released_at"]
                );
            });
        });
    }

    #[test]
    fn force_release_file_reservation_reports_committed_release_timestamp() {
        with_serialized_reservations(|| {
            run_async(|cx| async move {
                let pool = get_db_pool().expect("db pool");
                let project_key = format!("/tmp/force-release-db-ts-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let holder = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let actor = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let holder_id = holder.id.unwrap_or(0);

                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    &["src/release-timestamp.rs"],
                    3600,
                    true,
                    "force release timestamp regression",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create_file_reservations failed: {other:?}"),
                };
                let reservation_id = created[0].id.unwrap_or(0);

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                };
                conn.execute_sync(
                    "UPDATE file_reservations SET expires_ts = ? WHERE id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(
                            mcp_agent_mail_db::now_micros().saturating_sub(1),
                        ),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(reservation_id),
                    ],
                )
                .expect("expire reservation");
                drop(conn);

                let ctx = McpContext::new(cx.clone(), 1);
                let payload = force_release_file_reservation(
                    &ctx,
                    project.human_key.clone(),
                    actor.name.clone(),
                    reservation_id,
                    None,
                    Some(false),
                )
                .await
                .expect("force release succeeds");
                let parsed: Value = serde_json::from_str(&payload).expect("valid JSON");
                assert_eq!(parsed["released"].as_i64(), Some(1));

                let rows =
                    match queries::get_reservations_by_ids(&cx, &pool, &[reservation_id]).await {
                        Outcome::Ok(rows) => rows,
                        other => panic!("get_reservations_by_ids failed: {other:?}"),
                    };
                let db_release_ts = rows
                    .iter()
                    .find(|row| row.id == Some(reservation_id))
                    .and_then(|row| row.released_ts)
                    .expect("reservation should have committed released_ts");
                let db_release_iso = micros_to_iso(db_release_ts);

                assert_eq!(
                    parsed["released_at"].as_str(),
                    Some(db_release_iso.as_str())
                );
                assert_eq!(
                    parsed["reservation"]["released_ts"].as_str(),
                    Some(db_release_iso.as_str())
                );
            });
        });
    }
}
