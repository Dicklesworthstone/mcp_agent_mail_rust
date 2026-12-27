//! Bounded recovery of agent profiles from the live mailbox.
//!
//! Lifecycle transitions commit to SQLite before their best-effort archive
//! write. If both the queue and its journal are lost, reconstructing an old
//! profile can restore an identity that was retired or deregistered. This
//! maintenance pass repairs those profiles without changing mailbox rows or
//! relying on another registration, message, or client read.

mod durability;
mod observation;
mod retry;

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use asupersync::{Cx, Outcome};
use fastmcp_core::block_on;
use git2::{ErrorCode, ObjectType, Oid, Repository, Tree};
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::{DbConn, DbError, DbPool, corruption_circuit_breaker};
use serde::Serialize;
use serde_json::{Value, json};

use self::retry::{Candidate, ConflictCache, Failure, RetryQueue};
use super::reservation_reconcile::HistoryPace;
use super::{CommittedDirectories, CommittedEntry};
use crate::{ProjectArchive, StorageError};

const IDS_PER_BATCH: i64 = 32;
const MAX_REPAIRS_PER_BATCH: usize = 4;
const MAX_PROFILE_BYTES: usize = 128 * 1024;

/// Default-on for file-backed mailboxes, independently of message repair and
/// destructive retention. Invalid overrides fail disabled.
#[must_use]
pub fn enabled(config: &Config) -> bool {
    mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(&config.database_url).is_some()
        && parse_enabled(
            mcp_agent_mail_core::config::process_env_value("AM_AGENT_ARCHIVE_RECONCILE_ENABLED")
                .as_deref(),
        )
}

fn parse_enabled(raw: Option<&str>) -> bool {
    raw.is_none_or(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

// Restrict both identity sources before their joins. The complete byte bound
// spans agent/project fields and can prevent the runtime engine from pushing
// an outer ID predicate down through the join. Keep duplicate-name authority
// in this same statement, and never materialize registration_token in the
// derived source even though the final projection would omit it.
const SOURCE_SQL: &str = "SELECT a.id, a.name, a.program, a.model, a.task_description, \
                a.inception_ts, a.last_active_ts, a.attachments_policy, a.contact_policy, \
                a.reaper_exempt, a.retired_at, d.deregistered_at, \
                p.slug AS project_slug, p.human_key AS project_key, \
                a.project_id, p.created_at AS project_created_at \
         FROM (SELECT id, project_id, name, program, model, task_description, \
                      inception_ts, last_active_ts, attachments_policy, contact_policy, \
                      reaper_exempt, retired_at FROM agents WHERE id = ?1) a \
         JOIN projects p ON p.id = a.project_id \
         LEFT JOIN (SELECT agent_id, deregistered_at FROM agent_deregistrations \
                    WHERE agent_id = ?1) d ON d.agent_id = a.id \
         WHERE length(CAST(a.name AS BLOB)) + length(CAST(a.program AS BLOB)) + \
               length(CAST(a.model AS BLOB)) + length(CAST(a.task_description AS BLOB)) + \
               length(CAST(a.attachments_policy AS BLOB)) + length(CAST(a.contact_policy AS BLOB)) + \
               length(CAST(p.slug AS BLOB)) + length(CAST(p.human_key AS BLOB)) <= ?2 \
               AND NOT EXISTS (SELECT 1 FROM agents other WHERE other.project_id = a.project_id \
                   AND other.id != a.id AND other.name = a.name COLLATE NOCASE)";

/// A finite round prevents continuously registered identities from starving
/// old lifecycle changes. Restarting or changing the live pool starts a new
/// round; cursors never authorize a write or a deletion. Transient failures
/// retain only IDs in a bounded retry lane instead of waiting for a full round.
/// Proven conflicts retain bounded fingerprints; every roster visit checks
/// their current authority before suppressing a repeated refusal. A finished
/// round rests in proportion to its own length; retries keep their deadlines.
#[derive(Debug, Default)]
pub struct AgentReconcileCursor {
    source_identity: String,
    after: i64,
    ceiling: Option<i64>,
    pace: HistoryPace,
    retries: RetryQueue,
    conflicts: ConflictCache,
    next_lane_is_retry: bool,
}

impl AgentReconcileCursor {
    /// Scheduling only: source and checkpoint generation checks still precede
    /// every retry. A restart reconstructs these deadlines from retained debt.
    #[must_use]
    pub fn next_retry_at(&self) -> Option<Instant> {
        self.retries.next_ready_at()
    }

    #[must_use]
    pub fn has_retry_capacity(&self) -> bool {
        self.retries.has_capacity()
    }

    fn advance(&mut self, id: i64) {
        self.after = id;
        if self.ceiling == Some(id) {
            self.ceiling = None;
        }
    }
}

/// Counts describe one bounded pass, not whole-mailbox durability.
#[derive(Debug, Default, Serialize)]
pub struct AgentReconcileReport {
    pub scanned: usize,
    pub unchanged: usize,
    pub repaired: usize,
    pub deferred: usize,
    pub deferred_transient: usize,
    pub retry_len: usize,
    pub scan_advanced: bool,
    /// Still-conflicting profiles whose exact authority has not changed.
    /// These are not healthy/unchanged profiles or productive retry debt.
    pub suppressed_conflicts: usize,
    pub conflict_len: usize,
    /// Capacity evictions lose only suppression, never repair obligations.
    pub conflict_evicted: usize,
    pub interrupted: bool,
    /// An execution limit or an unfinished, productive finite scan needs a
    /// bounded follow-up. This is not a count of missing lifecycle artifacts.
    pub budget_exhausted: bool,
}

#[derive(Debug, PartialEq)]
struct AgentSource {
    id: i64,
    project_id: i64,
    project_created_at: i64,
    project_slug: String,
    project_key: String,
    profile: Value,
}

fn invalid(message: impl Into<String>) -> StorageError {
    StorageError::InvalidPath(message.into())
}

fn source_error(error: impl std::fmt::Display) -> String {
    let error = DbError::Sqlite(error.to_string());
    corruption_circuit_breaker().observe_error(&error);
    format!("agent reconciliation source query failed: {error}")
}

fn outcome<T, E: std::fmt::Display>(value: Outcome<T, E>) -> Result<T, String> {
    match value {
        Outcome::Ok(value) => Ok(value),
        Outcome::Err(error) => Err(source_error(error)),
        Outcome::Cancelled(_) => Err("agent reconciliation source read cancelled".into()),
        Outcome::Panicked(_) => Err("agent reconciliation source read panicked".into()),
    }
}

fn validate_source(pool: &DbPool, config: &Config) -> Result<(), String> {
    let selected =
        mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(&config.database_url)
            .ok_or("agent reconciliation requires a file-backed source")?;
    let selected = fs::canonicalize(selected).map_err(|error| error.to_string())?;
    let source = fs::canonicalize(pool.sqlite_path()).map_err(|error| error.to_string())?;
    if source != selected || pool.search_identity_path() != pool.sqlite_path() {
        return Err("agent reconciliation pool is not the configured live database".into());
    }
    let pool_root = fs::canonicalize(pool.storage_root()).map_err(|error| error.to_string())?;
    let configured_root =
        fs::canonicalize(&config.storage_root).map_err(|error| error.to_string())?;
    if pool_root != configured_root {
        return Err("agent reconciliation pool and archive roots do not match".into());
    }
    Ok(())
}

struct AgentSelection {
    candidates: Vec<Candidate>,
    after: i64,
    ceiling: Option<i64>,
}

fn select_ids(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    cursor: &mut AgentReconcileCursor,
) -> Result<Vec<Candidate>, String> {
    let identity = pool.sqlite_identity_key();
    if cursor.source_identity != identity {
        *cursor = AgentReconcileCursor {
            source_identity: identity,
            ..Default::default()
        };
    }
    durability::seed_retries(config, cursor);
    let conn = outcome(block_on(pool.acquire(cx)))?;
    // Discovery gates both the roster and retries. Quarantine a failed reader
    // without catching publication or replacing the retry queue's lifetime lock.
    // Its scan hints remain local until every query and decode has succeeded.
    let selected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        select_ids_from_connection(&conn, cursor)
    }))
    .unwrap_or_else(|_| {
        Err(Failure::source_unavailable(
            "agent archive discovery read panicked",
        ))
    });
    if selected.as_ref().is_err_and(|error| error.transient) {
        mcp_agent_mail_db::close_db_conn(conn.detach(), "failed agent archive discovery read");
    }
    let selected = selected.map_err(|error| error.detail)?;
    cursor.after = selected.after;
    cursor.ceiling = selected.ceiling;
    Ok(selected.candidates)
}

fn select_ids_from_connection(
    conn: &DbConn,
    cursor: &AgentReconcileCursor,
) -> Result<AgentSelection, Failure> {
    let query = |sql: &str, params: &[mcp_agent_mail_db::sqlmodel_core::Value]| {
        #[cfg(test)]
        tests::discovery_read_fault(conn)?;
        conn.query_sync(sql, params)
            .map_err(Failure::source_unavailable)
    };
    let mode = query("PRAGMA query_only", &[])?;
    if mode
        .first()
        .ok_or("source query-only mode was not reported")?
        .get_as::<i64>(0)
        .map_err(source_error)?
        != 0
    {
        return Err("query-only snapshots cannot authorize agent archive repair".into());
    }
    let mut after = cursor.after;
    let mut ceiling = cursor.ceiling;
    let now = Instant::now();
    // Without a ceiling the roster page below is empty and only retries run.
    if ceiling.is_none() && !cursor.pace.resting(now) {
        let rows = query("SELECT COALESCE(MAX(id), 0) AS max_id FROM agents", &[])?;
        ceiling = Some(
            rows.first()
                .ok_or("agent ID aggregate returned no row")?
                .get_named::<i64>("max_id")
                .map_err(source_error)?,
        );
        after = 0;
    }
    // Snapshot the ready lane once. A first deferral in this batch cannot be
    // attempted again until the next call, and selection never removes debt.
    let retries = cursor.retries.ready_ids(now);
    let scan_limit = IDS_PER_BATCH - i64::try_from(retries.len()).expect("bounded retry count");
    let rows = query(
        "SELECT id FROM agents WHERE id > ? AND id <= ? ORDER BY id ASC LIMIT ?",
        &[after.into(), ceiling.unwrap_or(0).into(), scan_limit.into()],
    )?;
    if rows.is_empty() {
        ceiling = None;
    }
    let scan = rows
        .into_iter()
        .map(|row| row.get_named::<i64>("id").map_err(source_error))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AgentSelection {
        candidates: retry::interleave(scan, retries, cursor.next_lane_is_retry),
        after,
        ceiling,
    })
}

fn timestamp(value: i64) -> Result<String, String> {
    if chrono::DateTime::from_timestamp_micros(value).is_none() {
        return Err("agent timestamp cannot be represented faithfully".into());
    }
    Ok(mcp_agent_mail_db::micros_to_iso(value))
}

fn read_source(cx: &Cx, pool: &DbPool, id: i64) -> Result<AgentSource, Failure> {
    let conn = outcome(block_on(pool.acquire(cx))).map_err(Failure::transient)?;
    let result = read_source_connection(&conn, id);
    if result.as_ref().is_err_and(|error| error.transient) {
        // A failed pager must not be returned to the worker's single idle
        // slot. Conflicting metadata from a successful query is not such a
        // failure and must not cause engine churn.
        mcp_agent_mail_db::close_db_conn(conn.detach(), "failed agent archive source read");
    }
    result
}

fn read_source_connection(conn: &DbConn, id: i64) -> Result<AgentSource, Failure> {
    // Initial observation and both-locks-held revalidation share this narrow
    // boundary. The caller retires a transiently failed reader; publication
    // itself remains outside the catch and owned by the worker supervisor.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(test)]
        tests::source_read_panic(conn, id, false);
        let result = read_source_connection_inner(conn, id);
        #[cfg(test)]
        tests::source_read_panic(conn, id, true);
        result
    }))
    .unwrap_or_else(|_| {
        // A panic payload may contain private profile data. Retain the ID as
        // retry debt, never the payload or an incomplete source projection.
        Err(Failure::source_unavailable(
            "agent archive source read panicked",
        ))
    })
}

fn read_source_connection_inner(conn: &DbConn, id: i64) -> Result<AgentSource, Failure> {
    // One statement observes identity, lifecycle ledger and project together.
    // Do not select registration_token, even temporarily. The raw text bound
    // precedes materialization; serialization has its own bound below.
    let rows = conn
        .query_sync(SOURCE_SQL, &[id.into(), (MAX_PROFILE_BYTES as i64).into()])
        .map_err(Failure::source_unavailable)?;
    let [row] = rows.as_slice() else {
        return Err(
            "agent missing, oversized, or lacking unambiguous project/name authority".into(),
        );
    };
    if id <= 0 || row.get_named::<i64>("id").map_err(source_error)? != id {
        return Err("agent source identity does not match the requested ID".into());
    }
    let text = |name| row.get_named::<String>(name).map_err(source_error);
    let name = text("name")?;
    let project_slug = text("project_slug")?;
    crate::validate_archive_component("agent name", &name).map_err(|error| error.to_string())?;
    crate::validate_archive_component("project slug", &project_slug)
        .map_err(|error| error.to_string())?;
    let project_key = text("project_key")?;
    if !Path::new(&project_key).is_absolute() {
        return Err("agent project human_key must be absolute".into());
    }
    let retired_at = row
        .get_named::<Option<i64>>("retired_at")
        .map_err(source_error)?;
    let deregistered_at = row
        .get_named::<Option<i64>>("deregistered_at")
        .map_err(source_error)?;
    let reaper_exempt = row
        .get_named::<i64>("reaper_exempt")
        .map_err(source_error)?;
    if !matches!(reaper_exempt, 0 | 1) {
        return Err("agent reaper exemption is not boolean".into());
    }
    let profile = json!({
        "id": id,
        "project_id": row.get_named::<i64>("project_id").map_err(source_error)?,
        "name": name,
        "program": text("program")?,
        "model": text("model")?,
        "task_description": text("task_description")?,
        "inception_ts": timestamp(row.get_named::<i64>("inception_ts").map_err(source_error)?)?,
        "last_active_ts": timestamp(row.get_named::<i64>("last_active_ts").map_err(source_error)?)?,
        "attachments_policy": text("attachments_policy")?,
        "contact_policy": text("contact_policy")?,
        "reaper_exempt": reaper_exempt != 0,
        "retired_at": retired_at.map(timestamp).transpose()?,
        "deregistered_at": deregistered_at.map(timestamp).transpose()?,
    });
    if serde_json::to_vec(&profile)
        .map_err(|error| error.to_string())?
        .len()
        > MAX_PROFILE_BYTES
    {
        return Err("serialized agent profile exceeds the byte bound".into());
    }
    Ok(AgentSource {
        id,
        project_id: row.get_named::<i64>("project_id").map_err(source_error)?,
        project_created_at: row
            .get_named::<i64>("project_created_at")
            .map_err(source_error)?,
        project_slug,
        project_key,
        profile,
    })
}

pub(super) struct Artifact {
    pub(super) bytes: Vec<u8>,
    pub(super) value: Value,
}

fn decode_artifact(bytes: Vec<u8>) -> crate::Result<Artifact> {
    if bytes.len() > MAX_PROFILE_BYTES {
        return Err(invalid("agent metadata exceeds the artifact byte bound"));
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    if !value.is_object() {
        return Err(invalid(
            "agent metadata must be a JSON object; existing evidence retained",
        ));
    }
    Ok(Artifact { bytes, value })
}

pub(super) fn read_artifact(path: &Path) -> crate::Result<Option<Artifact>> {
    if crate::path_existing_prefix_has_symlink(path)? {
        return Err(invalid("agent metadata path contains a symlink"));
    }
    let file = match mcp_agent_mail_core::disk::open_regular_file_no_follow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_PROFILE_BYTES as u64 {
        return Err(invalid("agent metadata is not a bounded regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    decode_artifact(bytes).map(Some)
}

pub(super) fn head_tree(repo: &Repository) -> crate::Result<Option<Tree<'_>>> {
    match repo.head() {
        Ok(head) => Ok(Some(head.peel_to_tree()?)),
        Err(error) if matches!(error.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn committed_artifact(
    repo: &Repository,
    tree: Option<&Tree<'_>>,
    path: &str,
) -> crate::Result<Option<Artifact>> {
    let Some(tree) = tree else { return Ok(None) };
    let entry = match tree.get_path(Path::new(path)) {
        Ok(entry) => CommittedEntry::of(&entry),
        Err(error) if error.code() == ErrorCode::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    listed_artifact(repo, entry).map(Some)
}

/// The same through the directories of a pass, which lists each one once: with
/// thousands of leases, reading theirs again was most of a check. The file
/// itself is read every time.
pub(super) fn committed_artifact_in(
    directories: &CommittedDirectories,
    repo: &Repository,
    tree: Option<&Tree<'_>>,
    path: &str,
) -> crate::Result<Option<Artifact>> {
    let Some(tree) = tree else { return Ok(None) };
    directories
        .lookup(repo, tree.id(), path)?
        .map(|entry| listed_artifact(repo, entry))
        .transpose()
}

/// The metadata file a committed directory lists.
fn listed_artifact(repo: &Repository, entry: CommittedEntry) -> crate::Result<Artifact> {
    if entry.kind() != ObjectType::Blob || !matches!(entry.filemode(), 0o100644 | 0o100755) {
        return Err(invalid("committed agent metadata is not a regular file"));
    }
    let (size, kind) = repo.odb()?.read_header(entry.id())?;
    if kind != ObjectType::Blob || size > MAX_PROFILE_BYTES {
        return Err(invalid(
            "committed agent metadata exceeds the artifact byte bound",
        ));
    }
    decode_artifact(repo.find_blob(entry.id())?.content().to_vec())
}

fn profile_timestamp(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(value) => value
            .trim()
            .parse()
            .ok()
            .or_else(|| mcp_agent_mail_core::iso_to_micros(value.trim())),
        _ => None,
    }
}

fn validate_profile(source: &AgentSource, profile: &Value) -> crate::Result<()> {
    if profile.get("name") != source.profile.get("name") {
        return Err(invalid(
            "archived agent name conflicts with the live identity; preserved",
        ));
    }
    for field in ["inception_ts", "registered_ts"] {
        if let Some(value) = profile.get(field).filter(|value| !value.is_null()) {
            let observed = profile_timestamp(value);
            let expected = profile_timestamp(&source.profile["inception_ts"]);
            if observed.is_none() || observed != expected {
                return Err(invalid(
                    "archived agent inception conflicts with the live identity; preserved",
                ));
            }
        }
    }
    // Deregistration is permanent. A missing live ledger cannot authorize
    // clearing a surviving tombstone, even after a damaged DB was admitted.
    if let Some(value) = profile
        .get("deregistered_at")
        .filter(|value| !value.is_null())
    {
        let observed = profile_timestamp(value);
        let expected = profile_timestamp(&source.profile["deregistered_at"]);
        if observed.is_none() || observed != expected {
            return Err(invalid(
                "archived deregistration conflicts with the live ledger; preserved",
            ));
        }
    }
    if source.profile["deregistered_at"].is_null()
        && profile
            .get("task_description")
            .and_then(Value::as_str)
            .is_some_and(
                mcp_agent_mail_db::models::task_description_uses_reserved_deregistered_prefix,
            )
        && profile
            .get("contact_policy")
            .and_then(Value::as_str)
            .is_some_and(|policy| policy.eq_ignore_ascii_case("block_all"))
    {
        return Err(invalid(
            "archived legacy deregistration conflicts with the live ledger; preserved",
        ));
    }
    Ok(())
}

fn validate_project(source: &AgentSource, metadata: &Value) -> crate::Result<()> {
    let key = metadata.get("human_key").and_then(Value::as_str);
    if metadata.get("slug").and_then(Value::as_str) != Some(source.project_slug.as_str())
        || key.is_none_or(|key| {
            !Path::new(key).is_absolute()
                || mcp_agent_mail_core::resolve_project_path(key)
                    != mcp_agent_mail_core::resolve_project_path(&source.project_key)
        })
    {
        return Err(invalid(
            "archived project authority conflicts with the live agent; preserved",
        ));
    }
    Ok(())
}

fn merge_metadata(
    committed: Option<&Artifact>,
    working: Option<&Artifact>,
    authoritative: &Value,
    profile: bool,
) -> Value {
    let mut merged = committed
        .map(|artifact| artifact.value.clone())
        .unwrap_or_else(|| json!({}));
    let object = merged.as_object_mut().expect("validated metadata object");
    if let Some(working) = working {
        object.extend(
            working
                .value
                .as_object()
                .expect("validated working object")
                .clone(),
        );
    }
    let activity_only = profile
        && authoritative.as_object().is_some_and(|fields| {
            fields
                .iter()
                .filter(|(key, _)| key.as_str() != "last_active_ts")
                .all(|(key, value)| object.get(key) == Some(value))
        });
    for (key, value) in authoritative
        .as_object()
        .expect("authoritative metadata object")
    {
        // Activity flushes are frequent. They do not warrant another Git
        // commit when the archived identity and lifecycle already agree.
        if key != "last_active_ts" || !activity_only || !object.contains_key(key) {
            object.insert(key.clone(), value.clone());
        }
    }
    object.remove("registration_token");
    merged
}

fn serialized_metadata(value: &Value) -> crate::Result<Vec<u8>> {
    let bytes = serde_json::to_vec_pretty(value)?;
    if bytes.len() > MAX_PROFILE_BYTES {
        return Err(invalid(
            "merged agent metadata exceeds the artifact byte bound",
        ));
    }
    Ok(bytes)
}

fn reconcile_agent(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    original: &AgentSource,
    stop: &AtomicBool,
) -> Result<bool, Failure> {
    checkpoint(cx, stop)?;
    // Complete profiles and proven conflicts can be observed without competing
    // with publishers. A conflict needs neither another source checkout nor a
    // publication fence: it only retains evidence from these readable inputs.
    let observed = if let Some(observation) = observation::observe_profile(config, original) {
        checkpoint(cx, stop)?;
        Some(observation?)
    } else {
        None
    };
    // Checkout can wait for pool capacity, validation, or database startup.
    // None of those waits may retain the global archive publication fence.
    // Keep the connection until the source is reread under both archive locks,
    // so a lifecycle change during checkout or lock admission is still seen.
    let checkout = pool.acquire(cx);
    #[cfg(test)]
    let checkout = tests::observe_checkout_pending(checkout);
    let conn = outcome(block_on(checkout)).map_err(Failure::transient)?;
    // A complete observation is revalidated after checkout, including any wait.
    // It never authorizes publication: a failed observation is dropped before
    // the guarded path rereads both source and archive below.
    if let Some(observed) = observed {
        checkpoint(cx, stop)?;
        #[cfg(test)]
        tests::after_profile_observation(&conn);
        let source = match read_source_connection(&conn, original.id) {
            Ok(source) => source,
            Err(error) => {
                if error.transient {
                    mcp_agent_mail_db::close_db_conn(
                        conn.detach(),
                        "failed agent archive observation source read",
                    );
                }
                return Err(error);
            }
        };
        let complete = observed.matches_source(&source).unwrap_or(false)
            && observed.still_complete().unwrap_or(false);
        checkpoint(cx, stop)?;
        if complete {
            return Ok(false);
        }
    }
    // Profile recovery shares the archive-maintenance worker with messages
    // and release history. Never retain its source lease behind an unrelated
    // archive publisher, or bypass that publisher to restore a tombstone.
    let _mutation = crate::ArchiveMutationGuard::try_begin_repair(&config.storage_root, || {
        stop.load(Ordering::Acquire) || cx.checkpoint().is_err()
    })?;
    let archive = crate::ensure_archive(config, &original.project_slug)?;
    let mut source_failure = None;
    let publish = || {
        checkpoint(cx, stop)?;
        // Lock waits must not publish an already-obsolete snapshot. Release
        // the SQL connection before profile/Git publication. A later lifecycle
        // mutation is intentionally reconciled on the next finite round.
        let source = match read_source_connection(&conn, original.id) {
            Ok(source) => {
                drop(conn);
                source
            }
            Err(error) => {
                if error.transient {
                    mcp_agent_mail_db::close_db_conn(
                        conn.detach(),
                        "failed agent archive publication source read",
                    );
                } else {
                    drop(conn);
                }
                // with_repair_lock returns StorageError. Preserve the typed
                // source classification outside that closure rather than
                // guessing whether its rendered InvalidPath text was SQL.
                let detail = error.detail.clone();
                source_failure = Some(error);
                return Err(invalid(detail));
            }
        };
        if source.project_slug != original.project_slug
            || source.project_key != original.project_key
            || source.profile["name"] != original.profile["name"]
            || source.profile["inception_ts"] != original.profile["inception_ts"]
        {
            return Err(invalid(
                "agent identity changed while awaiting archive publication; deferred",
            ));
        }
        publish_profile(cx, &archive, config, &source, stop)
    };
    archive
        .with_repair_lock(
            || stop.load(Ordering::Acquire) || cx.checkpoint().is_err(),
            publish,
        )
        .map_err(|error| source_failure.unwrap_or_else(|| error.into()))
}

fn publish_profile(
    cx: &Cx,
    archive: &ProjectArchive,
    config: &Config,
    source: &AgentSource,
    stop: &AtomicBool,
) -> crate::Result<bool> {
    checkpoint(cx, stop)?;
    let plan = observation::ProfilePlan::read(archive, source)?;
    if plan.is_complete() {
        return Ok(false);
    }
    // All artifacts and source authority are validated before the first
    // replacement. Unrelated staged files never enter this explicit path set.
    for target in &plan.targets {
        checkpoint(cx, stop)?;
        if target
            .working
            .as_ref()
            .is_none_or(|artifact| artifact.bytes != target.bytes)
        {
            crate::ensure_parent_dir(&target.path)?;
            crate::atomic_write_bytes(&target.path, &target.bytes, true)?;
        }
    }
    checkpoint(cx, stop)?;
    crate::commit_paths_with_retry(
        &plan.repo_root,
        config,
        &format!("repair: reconcile agent {} profile", plan.name),
        &[&plan.targets[0].relative, &plan.targets[1].relative],
    )?;
    let verified = Repository::open(&plan.repo_root)?;
    let verified_tree =
        head_tree(&verified)?.ok_or_else(|| invalid("agent profile commit lacks HEAD"))?;
    for target in plan.targets {
        let entry = verified_tree.get_path(Path::new(&target.relative))?;
        if entry.kind() != Some(ObjectType::Blob)
            || !matches!(entry.filemode(), 0o100644 | 0o100755)
            || entry.id() != Oid::hash_object(ObjectType::Blob, &target.bytes)?
        {
            return Err(invalid(
                "agent profile Git verification failed; files retained",
            ));
        }
        // A tree reference alone cannot prove that its object survived a
        // failed/corrupt object write. Verify the stored payload as well.
        let blob = verified.find_blob(entry.id())?;
        if blob.content() != target.bytes.as_slice() {
            return Err(invalid(
                "agent profile Git blob differs from repaired bytes; files retained",
            ));
        }
    }
    Ok(true)
}

fn checkpoint(cx: &Cx, stop: &AtomicBool) -> crate::Result<()> {
    if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "agent profile repair cancelled",
        )
        .into());
    }
    Ok(())
}

/// Repair at most four profiles while inspecting at most 32 identities.
///
/// Uses only the configured live pool. Missing/ambiguous source rows,
/// conflicting identity evidence, symlinks and oversized metadata defer;
/// another finite round checks them. Proven identity/lifecycle/project
/// conflicts suppress repeat refusals only while fresh source and exact
/// working/committed evidence retain the same fingerprint. These bounded
/// hints never suppress source/I/O failures or authorize a write. Tokens are
/// never selected or archived.
/// SQL connections are released before profile/Git publication, and each
/// successful repair verifies its exact bytes in Git HEAD. A concurrent later
/// lifecycle change can require a later pass; this is eventual convergence.
/// Database admission is nonblocking and precedes selection and each source
/// read. Transient archive/source failures retain ID-only retry obligations
/// with bounded backoff. Retry and roster work share the original batch budget;
/// a full retry queue never discards debt or advances past unadmitted scan work.
/// Already complete profiles use a bounded read-only source/working/HEAD proof
/// without publication admission. This is a point-in-time observation, not an
/// index-parity claim or authority to reuse a plan after any lock wait.
/// Publication uses the native repair fence and bounded project-lock admission.
/// Filesystem, SQL and Git operations after admission have no hard deadline.
///
/// # Errors
///
/// Refuses foreign or query-only sources, selection errors and open corruption
/// breakers. Per-identity failures retain evidence and count as deferred.
pub fn reconcile_agent_batch(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    cursor: &mut AgentReconcileCursor,
    stop: &AtomicBool,
) -> Result<AgentReconcileReport, String> {
    let mut report = AgentReconcileReport::default();
    if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
        report.interrupted = true;
        report.retry_len = cursor.retries.len();
        report.conflict_len = cursor.conflicts.len();
        return Ok(report);
    }
    if corruption_circuit_breaker().is_tripped() {
        return Err("agent reconciliation refused: source corruption breaker is open".into());
    }
    let round_was_open = cursor.ceiling.is_some();
    let candidates = {
        let _selection = mcp_agent_mail_db::write_barrier::try_begin_write_activity()
            .ok_or("agent reconciliation deferred: recovery promotion or admission contention")?;
        validate_source(pool, config)?;
        select_ids(cx, pool, config, cursor)?
    };
    if !round_was_open && cursor.ceiling.is_some() {
        cursor.pace.begin(Instant::now());
    }
    let selected_identity = cursor.source_identity.clone();
    let scan_started_after = cursor.after;
    let mut attempted = HashSet::new();
    let mut scan_blocked = false;
    for candidate in candidates {
        let id = candidate.id;
        if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
            report.interrupted = true;
            break;
        }
        if corruption_circuit_breaker().is_tripped() {
            return Err("agent reconciliation stopped: source corruption observed".into());
        }
        if !candidate.retry {
            if scan_blocked {
                continue;
            }
            // The retry obligation already owns this ID, including during its
            // cooldown. Advancing the scan cannot lose it. Do not reread a
            // profile twice when it appeared in both selected lanes.
            if cursor.retries.contains(id) || attempted.contains(&id) {
                cursor.advance(id);
                continue;
            }
            if !cursor.retries.can_admit(id) {
                scan_blocked = true;
                report.budget_exhausted = true;
                continue;
            }
        }
        if report.repaired >= MAX_REPAIRS_PER_BATCH {
            report.budget_exhausted = true;
            break;
        }
        let activity = mcp_agent_mail_db::write_barrier::try_begin_write_activity()
            .ok_or("agent reconciliation deferred: recovery promotion or admission contention")?;
        if pool.sqlite_identity_key() != selected_identity {
            return Err(
                "agent reconciliation source changed after selection; rescan required".into(),
            );
        }
        let result = read_source(cx, pool, id).and_then(|source| {
            let tickets =
                crate::recovery::message_reconcile::database::durability::profiles::tickets_for(
                    config,
                    &source.project_slug,
                    &source.profile,
                );
            let repaired = reconcile_agent(cx, pool, config, &source, stop)?;
            durability::confirm_repaired(cx, pool, config, &selected_identity, id, &tickets, stop);
            Ok(repaired)
        });
        // Do not keep database-promotion exclusion alive across diagnostics.
        // An interrupted publication leaves its files for the same cursor to
        // verify on retry, not a captured profile queued for later overwrite.
        drop(activity);
        if checkpoint(cx, stop).is_err() {
            report.interrupted = true;
            break;
        }
        attempted.insert(id);
        cursor.next_lane_is_retry = !candidate.retry;
        report.scanned += 1;
        match result {
            Ok(repaired) => {
                cursor.retries.forget(id);
                cursor.conflicts.forget(id);
                if repaired {
                    report.repaired += 1;
                } else {
                    report.unchanged += 1;
                }
            }
            Err(reason) => {
                let mut suppressed = false;
                if reason.transient {
                    cursor.conflicts.forget(id);
                    cursor.retries.defer(id, Instant::now());
                    report.deferred_transient += 1;
                } else {
                    cursor.retries.forget(id);
                    if let Some(fingerprint) = &reason.conflict_fingerprint {
                        suppressed = cursor.conflicts.matches(id, fingerprint);
                        if !suppressed {
                            report.conflict_evicted +=
                                usize::from(cursor.conflicts.remember(id, fingerprint.clone()));
                        }
                    } else {
                        // Malformed/unsafe or unreadable inputs do not prove
                        // the previous conflict still exists. Do not let a
                        // retained signature disguise the current failure.
                        cursor.conflicts.forget(id);
                    }
                }
                if suppressed {
                    report.suppressed_conflicts += 1;
                } else {
                    report.deferred += 1;
                    if !candidate.retry {
                        cursor.pace.record_deferred(1);
                    }
                    tracing::warn!(
                        target: "maintenance", event = "agent_archive_reconcile_deferred",
                        agent_id = id, reason = %reason.detail, transient = reason.transient,
                        conflict_retained = reason.conflict_fingerprint.is_some(),
                        "agent profile repair deferred; mailbox and conflicting evidence retained"
                    );
                }
            }
        }
        if !candidate.retry {
            cursor.advance(id);
        }
    }
    if cursor.ceiling.is_none() {
        cursor.pace.finish(Instant::now());
    }
    report.retry_len = cursor.retries.len();
    report.scan_advanced = cursor.after != scan_started_after;
    report.conflict_len = cursor.conflicts.len();
    // A full healthy page can hide a much older lifecycle change. Continue
    // this finite round at catch-up cadence rather than sleeping a minute per
    // page. A conflicting-only pass does not manufacture productive progress.
    report.budget_exhausted |= cursor.ceiling.is_some()
        && (report.repaired > 0
            || report.unchanged > 0
            || (report.scan_advanced && report.scanned == 0))
        && report.deferred == 0;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_enable_override_defaults_on_and_invalid_values_fail_disabled() {
        assert!(parse_enabled(None));
        for raw in ["true", " 1 ", "YES", "on"] {
            assert!(parse_enabled(Some(raw)), "{raw:?}");
        }
        for raw in ["false", "0", "off", "no", "", "typo"] {
            assert!(!parse_enabled(Some(raw)), "{raw:?}");
        }
    }

    #[test]
    fn agent_enable_override_never_starts_repair_for_memory_mailboxes() {
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_AGENT_ARCHIVE_RECONCILE_ENABLED", "true")],
            || {
                for database_url in [
                    "sqlite:///:memory:",
                    "sqlite+aiosqlite:///:memory:",
                    "sqlite://file:profile-repair?mode=memory&cache=shared",
                ] {
                    let config = Config {
                        database_url: database_url.into(),
                        ..Config::default()
                    };
                    assert!(!enabled(&config), "{database_url}");
                }
            },
        );
    }

    // The previous production statement is an equivalence oracle on the real
    // runtime engine. Independent expected fields/refusals below also guard
    // against both statements accidentally accepting incomplete authority.
    const PREVIOUS_SOURCE_SQL: &str = "SELECT a.id, a.name, a.program, a.model, a.task_description, \
                a.inception_ts, a.last_active_ts, a.attachments_policy, a.contact_policy, \
                a.reaper_exempt, a.retired_at, d.deregistered_at, \
                p.slug AS project_slug, p.human_key AS project_key \
         FROM agents a JOIN projects p ON p.id = a.project_id \
         LEFT JOIN agent_deregistrations d ON d.agent_id = a.id \
         WHERE a.id = ? AND \
               length(CAST(a.name AS BLOB)) + length(CAST(a.program AS BLOB)) + \
               length(CAST(a.model AS BLOB)) + length(CAST(a.task_description AS BLOB)) + \
               length(CAST(a.attachments_policy AS BLOB)) + length(CAST(a.contact_policy AS BLOB)) + \
               length(CAST(p.slug AS BLOB)) + length(CAST(p.human_key AS BLOB)) <= ? \
               AND NOT EXISTS (SELECT 1 FROM agents other WHERE other.project_id = a.project_id \
                   AND other.id != a.id AND other.name = a.name COLLATE NOCASE)";

    fn assert_source_projection_unchanged(
        conn: &DbConn,
        id: i64,
        byte_limit: usize,
    ) -> Vec<mcp_agent_mail_db::sqlmodel_core::Row> {
        let params = [id.into(), i64::try_from(byte_limit).unwrap().into()];
        let actual = conn.query_sync(SOURCE_SQL, &params).unwrap();
        let previous = conn.query_sync(PREVIOUS_SOURCE_SQL, &params).unwrap();
        assert_eq!(actual.len(), previous.len(), "source {id}");
        for (actual, previous) in actual.iter().zip(&previous) {
            let actual = actual.values().collect::<Vec<_>>();
            let previous = previous.values().collect::<Vec<_>>();
            // GH#404 appends numeric recovery identity to the old fourteen
            // fields; retain exact parity for every original projected value.
            assert_eq!(actual.len(), 16);
            assert_eq!(previous.len(), 14);
            assert_eq!(&actual[..14], previous, "source {id}");
        }
        actual
    }

    type ProfileObservationHook = Box<dyn FnOnce(&DbConn)>;

    std::thread_local! {
        static CHECKOUT_PENDING: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> =
            const { std::cell::RefCell::new(None) };
        static SOURCE_READ_PANIC: std::cell::Cell<Option<(i64, bool, usize)>> =
            const { std::cell::Cell::new(None) };
        static DISCOVERY_READ_FAULT: std::cell::Cell<Option<(usize, bool)>> =
            const { std::cell::Cell::new(None) };
        static PROFILE_OBSERVATION_AFTER_PREPARE: std::cell::RefCell<Option<ProfileObservationHook>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_profile_observation(conn: &DbConn) {
        let hook = PROFILE_OBSERVATION_AFTER_PREPARE.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook(conn);
        }
    }

    pub(super) fn discovery_read_fault(conn: &DbConn) -> Result<(), Failure> {
        let fault = DISCOVERY_READ_FAULT.with(|slot| {
            let (remaining, panic) = slot.get()?;
            slot.set((remaining > 1).then_some((remaining.saturating_sub(1), panic)));
            (remaining == 1).then_some(panic)
        });
        let Some(panic) = fault else {
            return Ok(());
        };
        // A connection-local witness distinguishes reader retirement from a
        // fresh selection accidentally reusing the same failed one-slot reader.
        conn.execute_raw("PRAGMA query_only = ON").unwrap();
        assert_eq!(
            conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                .get_as::<i64>(0)
                .unwrap(),
            1
        );
        assert!(!panic, "private-agent-discovery-panic-payload");
        conn.query_sync("SELECT * FROM missing_agent_discovery_probe", &[])
            .map(|_| ())
            .map_err(Failure::source_unavailable)
    }

    // Inject an unwind only at a real source-read boundary. The query and
    // archive/Git paths remain real; query_only is a connection-local witness
    // that the failed one-slot reader was retired rather than returned idle.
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
            panic!("private-agent-source-panic-payload");
        }
    }

    // Observe a real exhausted-pool wait, rather than guessing that a newly
    // spawned repair has reached checkout. The hook never replaces its future.
    pub(super) async fn observe_checkout_pending<T>(
        checkout: impl std::future::Future<Output = T>,
    ) -> T {
        let mut checkout = std::pin::pin!(checkout);
        std::future::poll_fn(|cx| {
            let result = checkout.as_mut().poll(cx);
            if result.is_pending() {
                CHECKOUT_PENDING.with(|hook| {
                    if let Some(pending) = hook.borrow_mut().take() {
                        let _ = pending.send(());
                    }
                });
            }
            result
        })
        .await
    }

    // Real process-global admission must not race unrelated libtests. File
    // sinks avoid a child blocking on full stdout/stderr pipes while we wait.
    fn isolate_admission_test() -> bool {
        use std::io::{Seek as _, SeekFrom};
        use std::time::{Duration, Instant};

        const CHILD: &str = "AM_TEST_AGENT_PROFILE_ADMISSION_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named libtest thread");
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let mut log = tempfile::tempfile().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name)
            .stdout(log.try_clone().unwrap())
            .stderr(log.try_clone().unwrap())
            .spawn()
            .expect("spawn isolated profile recovery test");
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut expired = false;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                expired = true;
                let _ = child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = child.wait().unwrap();
        log.seek(SeekFrom::Start(0)).unwrap();
        let mut output = String::new();
        log.read_to_string(&mut output).unwrap();
        assert!(
            !expired && status.success() && output.contains("1 passed; 0 failed"),
            "isolated {name} failed (timeout={expired}): {output}"
        );
        true
    }

    pub(super) fn with_mailbox(test: impl FnOnce(&Cx, &DbPool, &Config, &Path)) {
        if isolate_admission_test() {
            return;
        }
        mcp_agent_mail_core::config::with_isolated_default_storage_root_for_test(|_| {
            let temp = tempfile::tempdir().unwrap();
            let db_path = temp.path().join("mail.sqlite3");
            let storage_root = temp.path().join("archive");
            fs::create_dir_all(&storage_root).unwrap();
            let config = Config {
                database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&db_path),
                storage_root,
                ..Config::default()
            };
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
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(101, 'project', '/project', 1)").unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts, registration_token) \
                VALUES(101, 101, 'BlueLake', 'test', 'test', 'coordination', 1000000, 2000000, 'never-archive-this-secret')").unwrap();
            drop(conn);
            test(&cx, &pool, &config, temp.path());
        });
    }

    fn reconcile(cx: &Cx, pool: &DbPool, config: &Config) -> AgentReconcileReport {
        reconcile_agent_batch(
            cx,
            pool,
            config,
            &mut AgentReconcileCursor::default(),
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    pub(super) fn profile_path(config: &Config) -> std::path::PathBuf {
        config
            .storage_root
            .join("projects/project/agents/BlueLake/profile.json")
    }

    pub(super) fn assert_profile_committed(config: &Config) -> Value {
        let path = profile_path(config);
        let bytes = fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("never-archive-this-secret"));
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("registration_token").is_none());
        let repo = Repository::open(&config.storage_root).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        let entry = tree
            .get_path(Path::new("projects/project/agents/BlueLake/profile.json"))
            .unwrap();
        assert_eq!(repo.find_blob(entry.id()).unwrap().content(), bytes);
        value
    }

    #[test]
    fn agent_source_point_lookup_preserves_projection_with_unrelated_roster() {
        with_mailbox(|cx, pool, config, _| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(102, 'other', '/other', 1)").unwrap();
            // The same name in another project does not make this identity
            // ambiguous, and its independent tombstone must not leak across.
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(102, 102, 'BlueLake', 'other', 'other', 3000000, 4000000)").unwrap();
            conn.execute_raw(
                "UPDATE agents SET reaper_exempt = 1, retired_at = 123456789 WHERE id = 101",
            )
            .unwrap();
            conn.execute_raw("INSERT INTO agent_deregistrations(agent_id, deregistered_at) VALUES(101, 234567891), (102, 345678912)").unwrap();
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            for start in (1_000..5_096).step_by(128) {
                let agents = (start..start + 128)
                    .map(|id| {
                        let project = if id % 2 == 0 { 101 } else { 102 };
                        format!("({id},{project},'History{id}','test','test',1000000,2000000,'unrelated-secret')")
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                conn.execute_raw(&format!(
                    "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts,registration_token) VALUES {agents}"
                )).unwrap();
                let tombstones = (start..start + 128)
                    .step_by(2)
                    .map(|id| format!("({id},456789123)"))
                    .collect::<Vec<_>>()
                    .join(",");
                conn.execute_raw(&format!(
                    "INSERT INTO agent_deregistrations(agent_id,deregistered_at) VALUES {tombstones}"
                )).unwrap();
            }
            conn.execute_raw("COMMIT").unwrap();

            for id in [101, 102, 1_000, 1_001, 5_095, 9_999] {
                assert_source_projection_unchanged(&conn, id, MAX_PROFILE_BYTES);
            }
            let source = read_source_connection(&conn, 101).unwrap();
            assert_eq!(source.id, 101);
            assert_eq!(source.project_id, 101);
            assert_eq!(source.project_created_at, 1);
            assert_eq!(source.project_slug, "project");
            assert_eq!(source.project_key, "/project");
            assert_eq!(
                source.profile,
                json!({
                    "id": 101, "project_id": 101,
                    "name": "BlueLake", "program": "test", "model": "test",
                    "task_description": "coordination",
                    "inception_ts": timestamp(1_000_000).unwrap(),
                    "last_active_ts": timestamp(2_000_000).unwrap(),
                    "attachments_policy": "auto", "contact_policy": "auto",
                    "reaper_exempt": true,
                    "retired_at": timestamp(123_456_789).unwrap(),
                    "deregistered_at": timestamp(234_567_891).unwrap(),
                })
            );
            let other = read_source_connection(&conn, 102).unwrap();
            assert_eq!(other.project_slug, "other");
            assert_eq!(
                other.profile["deregistered_at"],
                timestamp(345_678_912).unwrap()
            );
            drop(conn);

            // Exercise the actual bounded selection and publication path for
            // this identity, not just direct execution of the projection.
            let mut cursor = AgentReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                after: 100,
                ceiling: Some(101),
                ..Default::default()
            };
            let report =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!(
                (report.scanned, report.repaired, report.deferred),
                (1, 1, 0)
            );
            assert_eq!(assert_profile_committed(config), source.profile);
            assert!(!config.storage_root.join("projects/other").exists());
            assert_eq!(read_source(cx, pool, 101).unwrap(), source);
        });
    }

    #[test]
    fn agent_source_point_lookup_preserves_ambiguity_lifecycle_and_byte_bounds() {
        with_mailbox(|cx, pool, config, _| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(102, 'other', '/other', 1)").unwrap();
            // Model legacy/recovered authority without the newer NOCASE
            // uniqueness guard. Recovery must independently reject ambiguity,
            // even when that schema protection is absent.
            conn.execute_raw("DROP INDEX idx_agents_project_name_nocase")
                .unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(102, 101, 'bluelake', 'test', 'test', 1000000, 2000000)").unwrap();
            assert!(assert_source_projection_unchanged(&conn, 101, MAX_PROFILE_BYTES).is_empty());
            assert!(!read_source_connection(&conn, 101).unwrap_err().transient);
            conn.execute_raw("UPDATE agents SET project_id = 102 WHERE id = 102")
                .unwrap();
            conn.execute_raw("INSERT INTO agent_deregistrations(agent_id, deregistered_at) VALUES(102, 345678912)").unwrap();
            assert_eq!(
                assert_source_projection_unchanged(&conn, 101, MAX_PROFILE_BYTES).len(),
                1
            );
            assert!(
                read_source_connection(&conn, 101).unwrap().profile["deregistered_at"].is_null()
            );
            conn.execute_raw("INSERT INTO agent_deregistrations(agent_id, deregistered_at) VALUES(101, 234567891)").unwrap();
            assert_source_projection_unchanged(&conn, 101, MAX_PROFILE_BYTES);
            assert_eq!(
                read_source_connection(&conn, 101).unwrap().profile["deregistered_at"],
                timestamp(234_567_891).unwrap()
            );
            conn.execute_raw("UPDATE agent_deregistrations SET deregistered_at = 'not-a-timestamp' WHERE agent_id = 101").unwrap();
            assert_source_projection_unchanged(&conn, 101, MAX_PROFILE_BYTES);
            assert!(!read_source_connection(&conn, 101).unwrap_err().transient);
            conn.execute_raw(
                "UPDATE agent_deregistrations SET deregistered_at = 234567891 WHERE agent_id = 101",
            )
            .unwrap();
            conn.execute_raw("UPDATE projects SET human_key = 'relative-project' WHERE id = 101")
                .unwrap();
            assert_source_projection_unchanged(&conn, 101, MAX_PROFILE_BYTES);
            assert!(
                read_source_connection(&conn, 101)
                    .unwrap_err()
                    .detail
                    .contains("must be absolute")
            );
            conn.execute_raw("UPDATE projects SET human_key = '/project' WHERE id = 101")
                .unwrap();

            conn.execute_raw("UPDATE agents SET program = 'pi', model = '模型', task_description = 'λ' WHERE id = 101").unwrap();
            let fields = [
                "BlueLake", "pi", "模型", "λ", "auto", "auto", "project", "/project",
            ];
            let raw_bytes = fields.into_iter().map(str::len).sum::<usize>();
            assert_eq!(
                assert_source_projection_unchanged(&conn, 101, raw_bytes).len(),
                1,
                "the raw byte limit is inclusive"
            );
            assert!(assert_source_projection_unchanged(&conn, 101, raw_bytes - 1).is_empty());
            let fixed_bytes = raw_bytes - "λ".len();
            let mut task = format!(
                "λ{}",
                "x".repeat(MAX_PROFILE_BYTES - fixed_bytes - "λ".len())
            );
            conn.execute_sync(
                "UPDATE agents SET task_description = ? WHERE id = 101",
                &[task.clone().into()],
            )
            .unwrap();
            assert_eq!(
                assert_source_projection_unchanged(&conn, 101, MAX_PROFILE_BYTES).len(),
                1
            );
            let serialized = read_source_connection(&conn, 101).unwrap_err();
            assert!(!serialized.transient);
            assert!(serialized.detail.contains("serialized agent profile"));
            task.push('x');
            conn.execute_sync(
                "UPDATE agents SET task_description = ? WHERE id = 101",
                &[task.into()],
            )
            .unwrap();
            assert!(assert_source_projection_unchanged(&conn, 101, MAX_PROFILE_BYTES).is_empty());
            assert!(!read_source_connection(&conn, 101).unwrap_err().transient);
            assert!(assert_source_projection_unchanged(&conn, 9_999, MAX_PROFILE_BYTES).is_empty());
            assert!(!read_source_connection(&conn, 9_999).unwrap_err().transient);
            assert!(!config.storage_root.join(".git").exists());
        });
    }

    fn exercise_failed_discovery(panic: bool) {
        if isolate_admission_test() {
            return;
        }
        // New-round mode/MAX/page reads, an ongoing round, and a round whose
        // remaining IDs disappeared all preserve their hints on read failure.
        for (after, ceiling, failing_query) in [
            (999, None, 1),
            (999, None, 2),
            (999, None, 3),
            (101, Some(102), 2),
            (98, Some(99), 2),
        ] {
            for prefer_retry in [false, true] {
                with_mailbox(|cx, pool, config, _| {
                    let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                    conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) \
                        VALUES(102, 101, 'GreenStone', 'test', 'test', 'unaffected', 1000000, 2000000)").unwrap();
                    drop(conn);
                    let before = [
                        read_source(cx, pool, 101).unwrap(),
                        read_source(cx, pool, 102).unwrap(),
                    ];
                    let mut cursor = AgentReconcileCursor {
                        source_identity: pool.sqlite_identity_key(),
                        after,
                        ceiling,
                        next_lane_is_retry: prefer_retry,
                        ..Default::default()
                    };
                    // Retain a previously backed-off, now-ready obligation.
                    let ready_since = Instant::now() - std::time::Duration::from_secs(2);
                    cursor.retries.defer(101, ready_since);
                    cursor.retries.defer(101, ready_since);
                    let saved = format!("{cursor:?}");
                    DISCOVERY_READ_FAULT.with(|slot| slot.set(Some((failing_query, panic))));
                    let error = select_ids(cx, pool, config, &mut cursor)
                        .expect_err("the selected discovery read must fail");
                    assert!(DISCOVERY_READ_FAULT.with(|slot| slot.get().is_none()));
                    assert_eq!(format!("{cursor:?}"), saved);
                    if panic {
                        assert!(error.contains("panicked"), "{error}");
                        assert!(!error.contains("private-agent-discovery-panic-payload"));
                    } else {
                        assert!(error.contains("source query failed"), "{error}");
                    }
                    let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                    assert_eq!(
                        conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                            .get_as::<i64>(0)
                            .unwrap(),
                        0,
                        "failed discovery reader was returned to the one-slot pool"
                    );
                    drop(conn);
                    assert!(crate::open_archive(config, "project").unwrap().is_none());
                    for source in &before {
                        assert_eq!(&read_source(cx, pool, source.id).unwrap(), source);
                    }

                    let stop = AtomicBool::new(false);
                    let mut repaired = 0;
                    for _ in 0..2 {
                        let report =
                            reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
                        assert!(!report.interrupted, "{report:?}");
                        assert_eq!(report.deferred, 0, "{report:?}");
                        repaired += report.repaired;
                    }
                    assert_eq!(repaired, 2);
                    assert_eq!(cursor.retries.len(), 0);
                    assert_profile_committed(config);
                    let relative = Path::new("projects/project/agents/GreenStone/profile.json");
                    let bytes = fs::read(config.storage_root.join(relative)).unwrap();
                    let repo = Repository::open(&config.storage_root).unwrap();
                    let tree = repo.head().unwrap().peel_to_tree().unwrap();
                    let entry = tree.get_path(relative).unwrap();
                    assert_eq!(repo.find_blob(entry.id()).unwrap().content(), bytes);
                    for source in &before {
                        assert_eq!(&read_source(cx, pool, source.id).unwrap(), source);
                    }
                    assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
                });
            }
        }
    }

    #[test]
    fn failed_discovery_queries_retire_readers_preserve_cursors_and_resume_profile_repair() {
        exercise_failed_discovery(false);
    }

    #[test]
    fn discovery_panics_retire_readers_preserve_cursors_and_resume_profile_repair() {
        exercise_failed_discovery(true);
    }

    #[test]
    fn discovery_query_only_refusal_keeps_the_healthy_reader_and_cursor() {
        with_mailbox(|cx, pool, config, _| {
            let mut cursor = AgentReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                after: 999,
                next_lane_is_retry: true,
                ..Default::default()
            };
            cursor.retries.defer(101, Instant::now());
            let saved = format!("{cursor:?}");
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            drop(conn);
            let error = select_ids(cx, pool, config, &mut cursor)
                .expect_err("a query-only source cannot authorize repair");
            assert!(error.contains("query-only"), "{error}");
            assert_eq!(format!("{cursor:?}"), saved);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                1,
                "a valid refusal must not retire a healthy connection"
            );
            conn.execute_raw("PRAGMA query_only = OFF").unwrap();
            drop(conn);
            assert!(crate::open_archive(config, "project").unwrap().is_none());
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    #[test]
    fn discovery_failure_preserves_checkpoint_ownership_and_retry_progress() {
        with_mailbox(|cx, pool, config, _| {
            let stop = AtomicBool::new(false);
            let mut cursor = AgentReconcileCursor::default();
            assert_eq!(
                cursor
                    .reconcile_checkpointed(cx, pool, config, &stop)
                    .unwrap()
                    .repaired,
                1
            );
            let previous = fs::read(profile_path(config)).unwrap();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE agents SET retired_at = 123456789 WHERE id = 101")
                .unwrap();
            drop(conn);
            cursor.after = 999;
            cursor.ceiling = None;
            cursor.next_lane_is_retry = true;
            cursor.retries.defer(101, Instant::now());
            let saved = format!("{cursor:?}");
            DISCOVERY_READ_FAULT.with(|slot| slot.set(Some((3, false))));
            assert!(select_ids(cx, pool, config, &mut cursor).is_err());
            assert!(DISCOVERY_READ_FAULT.with(|slot| slot.get().is_none()));
            assert_eq!(format!("{cursor:?}"), saved);
            assert_eq!(fs::read(profile_path(config)).unwrap(), previous);

            let mut competitor = AgentReconcileCursor::default();
            let error = competitor
                .reconcile_checkpointed(cx, pool, config, &stop)
                .unwrap_err();
            assert!(
                error.contains("checkpoint is owned by another worker"),
                "{error}"
            );
            assert_eq!(format!("{cursor:?}"), saved);
            let report = cursor
                .reconcile_checkpointed(cx, pool, config, &stop)
                .unwrap();
            assert_eq!(
                (report.repaired, report.deferred, report.retry_len),
                (1, 0, 0)
            );
            assert_eq!(
                assert_profile_committed(config)["retired_at"],
                timestamp(123_456_789).unwrap()
            );
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    #[test]
    fn source_panics_preserve_retry_debt_and_allow_other_profiles_to_converge() {
        if isolate_admission_test() {
            return;
        }
        for after_projection in [false, true] {
            // Read 1 discovers the source; read 2 revalidates it under the
            // publication locks. Both must retain the same retry obligation.
            for read_number in 1..=2 {
                with_mailbox(|cx, pool, config, _| {
                    let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                    conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) \
                        VALUES(102, 101, 'GreenStone', 'test', 'test', 'unaffected', 1000000, 2000000)").unwrap();
                    drop(conn);
                    SOURCE_READ_PANIC.with(|slot| {
                        slot.set(Some((101, after_projection, read_number)));
                    });
                    let mut cursor = AgentReconcileCursor::default();
                    let stop = AtomicBool::new(false);
                    let report =
                        reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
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
                    assert!(
                        !profile_path(config).exists(),
                        "failed source cannot publish"
                    );
                    let other = config
                        .storage_root
                        .join("projects/project/agents/GreenStone/profile.json");
                    let bytes = fs::read(&other).unwrap();
                    let repo = Repository::open(&config.storage_root).unwrap();
                    let tree = repo.head().unwrap().peel_to_tree().unwrap();
                    let entry = tree
                        .get_path(Path::new("projects/project/agents/GreenStone/profile.json"))
                        .unwrap();
                    assert_eq!(repo.find_blob(entry.id()).unwrap().content(), bytes);
                    let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                    assert_eq!(
                        conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                            .get_as::<i64>(0)
                            .unwrap(),
                        0,
                        "panicked reader must not be reused"
                    );
                    conn.execute_raw("UPDATE agents SET retired_at = 123456789 WHERE id = 101")
                        .unwrap();
                    drop(conn);
                    let recovered =
                        reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
                    assert_eq!(
                        (recovered.repaired, recovered.retry_len, recovered.deferred),
                        (1, 0, 0)
                    );
                    assert_eq!(
                        assert_profile_committed(config)["retired_at"],
                        timestamp(123_456_789).unwrap(),
                        "retry must read the new lifecycle, not the failed projection"
                    );
                    assert_eq!(reconcile(cx, pool, config).repaired, 0);
                    assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
                });
            }
        }
    }

    #[test]
    fn source_panic_error_is_redacted_and_metadata_conflicts_keep_the_reader() {
        with_mailbox(|cx, pool, _, _| {
            SOURCE_READ_PANIC.with(|slot| slot.set(Some((101, true, 1))));
            let failure = read_source(cx, pool, 101).unwrap_err();
            assert!(failure.transient);
            assert!(failure.detail.contains("panicked"));
            assert!(
                !failure
                    .detail
                    .contains("private-agent-source-panic-payload")
            );
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                0
            );
            conn.execute_raw("UPDATE projects SET human_key = 'relative-project' WHERE id = 101")
                .unwrap();
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            drop(conn);
            let failure = read_source(cx, pool, 101).unwrap_err();
            assert!(
                !failure.transient,
                "conflicting metadata is not an engine panic"
            );
            assert!(failure.detail.contains("must be absolute"));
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
    fn real_lifecycle_profiles_converge_after_lost_archive_writes_and_reopen() {
        with_mailbox(|cx, pool, config, scratch| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            let active = assert_profile_committed(config);
            let mut extended = active.clone();
            extended["extension"] = json!({"review": ["preserve", "this"]});
            crate::write_json(&profile_path(config), &extended, true).unwrap();
            crate::commit_paths_with_retry(
                &config.storage_root,
                config,
                "fixture: retain profile extension",
                &["projects/project/agents/BlueLake/profile.json"],
            )
            .unwrap();

            outcome(block_on(mcp_agent_mail_db::queries::set_agent_retired_at(
                cx,
                pool,
                101,
                Some(123_456_789),
            )))
            .unwrap();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE agents SET reaper_exempt = 1 WHERE id = 101")
                .unwrap();
            drop(conn);
            // No lifecycle archive op is delivered. A reopened live pool and
            // new maintenance cursor must independently recover the DB state.
            let reopened = mcp_agent_mail_db::DbPool::new(&mcp_agent_mail_db::DbPoolConfig {
                database_url: config.database_url.clone(),
                storage_root: Some(config.storage_root.clone()),
                min_connections: 1,
                max_connections: 1,
                run_migrations: false,
                ..Default::default()
            })
            .unwrap();
            let report = reconcile(cx, &reopened, config);
            assert_eq!(report.repaired, 1);
            assert_eq!(report.deferred, 0);
            let retired = assert_profile_committed(config);
            assert_eq!(retired["retired_at"], timestamp(123_456_789).unwrap());
            assert_eq!(retired["reaper_exempt"], true);
            assert_eq!(retired["extension"], extended["extension"]);
            let head = Repository::open(&config.storage_root)
                .unwrap()
                .head()
                .unwrap()
                .target();
            assert_eq!(reconcile(cx, &reopened, config).unchanged, 1);
            assert_eq!(
                Repository::open(&config.storage_root)
                    .unwrap()
                    .head()
                    .unwrap()
                    .target(),
                head
            );

            // Reconstruct from archive alone: the lifecycle state must survive
            // without salvage from the live DB or the retry journal.
            let retired_copy = scratch.join("retired-reconstructed.sqlite3");
            mcp_agent_mail_db::reconstruct::reconstruct_from_archive(
                &retired_copy,
                &config.storage_root,
            )
            .unwrap();
            let reconstructed =
                mcp_agent_mail_db::DbConn::open_file(retired_copy.to_string_lossy()).unwrap();
            let rows = reconstructed
                .query_sync(
                    "SELECT retired_at, reaper_exempt FROM agents WHERE name = 'BlueLake'",
                    &[],
                )
                .unwrap();
            assert_eq!(rows[0].get_named::<i64>("retired_at").unwrap(), 123_456_789);
            assert_eq!(rows[0].get_named::<i64>("reaper_exempt").unwrap(), 1);
            drop(reconstructed);

            outcome(block_on(mcp_agent_mail_db::queries::set_agent_retired_at(
                cx, &reopened, 101, None,
            )))
            .unwrap();
            assert_eq!(reconcile(cx, &reopened, config).repaired, 1);
            assert!(assert_profile_committed(config)["retired_at"].is_null());

            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                &reopened,
                101,
                234_567_891,
            )))
            .unwrap();
            assert_eq!(reconcile(cx, &reopened, config).repaired, 1);
            let deregistered = assert_profile_committed(config);
            assert_eq!(
                deregistered["deregistered_at"],
                timestamp(234_567_891).unwrap()
            );
            assert_eq!(deregistered["contact_policy"], "block_all");
            assert_eq!(deregistered["extension"], extended["extension"]);
            assert_eq!(reconcile(cx, &reopened, config).unchanged, 1);
            let deregistered_copy = scratch.join("deregistered-reconstructed.sqlite3");
            mcp_agent_mail_db::reconstruct::reconstruct_from_archive(
                &deregistered_copy,
                &config.storage_root,
            )
            .unwrap();
            let reconstructed =
                mcp_agent_mail_db::DbConn::open_file(deregistered_copy.to_string_lossy()).unwrap();
            let rows = reconstructed.query_sync("SELECT d.deregistered_at FROM agent_deregistrations d JOIN agents a ON a.id = d.agent_id WHERE a.name = 'BlueLake'", &[]).unwrap();
            assert_eq!(
                rows[0].get_named::<i64>("deregistered_at").unwrap(),
                234_567_891
            );
            let conn = outcome(block_on(reopened.acquire(cx))).unwrap();
            let rows = conn
                .query_sync("SELECT registration_token FROM agents WHERE id = 101", &[])
                .unwrap();
            assert_eq!(
                rows[0].get_named::<String>("registration_token").unwrap(),
                "never-archive-this-secret"
            );
        });
    }

    #[test]
    fn lost_profile_and_project_files_restore_committed_extensions() {
        with_mailbox(|cx, pool, config, scratch| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            let mut profile = assert_profile_committed(config);
            profile["extension"] = json!({"history": 7});
            crate::write_json(&profile_path(config), &profile, true).unwrap();
            crate::commit_paths_with_retry(
                &config.storage_root,
                config,
                "fixture: committed-only extension",
                &["projects/project/agents/BlueLake/profile.json"],
            )
            .unwrap();
            // Preserve displaced files as evidence instead of deleting them.
            fs::rename(profile_path(config), scratch.join("displaced-profile.json")).unwrap();
            fs::rename(
                config.storage_root.join("projects/project/project.json"),
                scratch.join("displaced-project.json"),
            )
            .unwrap();
            outcome(block_on(mcp_agent_mail_db::queries::set_agent_retired_at(
                cx,
                pool,
                101,
                Some(333_000_001),
            )))
            .unwrap();
            let report = reconcile(cx, pool, config);
            assert_eq!(report.repaired, 1);
            let repaired = assert_profile_committed(config);
            assert_eq!(repaired["extension"], profile["extension"]);
            assert_eq!(repaired["retired_at"], timestamp(333_000_001).unwrap());
            let project = read_artifact(&config.storage_root.join("projects/project/project.json"))
                .unwrap()
                .unwrap();
            assert_eq!(project.value["human_key"], "/project");
        });
    }

    #[test]
    fn malformed_foreign_and_permanent_deregistration_evidence_is_preserved() {
        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            let original = assert_profile_committed(config);
            for conflict in [
                json!({"name": "RedFox"}),
                json!({"name": "BlueLake", "inception_ts": "2026-09-20T00:00:00Z"}),
                json!({"name": "BlueLake", "deregistered_at": "2026-09-20T00:00:00Z"}),
                json!({"name": "BlueLake", "contact_policy": "block_all", "task_description": "[DEREGISTERED 2026-09-20T00:00:00Z] history"}),
            ] {
                crate::write_json(&profile_path(config), &conflict, true).unwrap();
                let before = fs::read(profile_path(config)).unwrap();
                let report = reconcile(cx, pool, config);
                assert_eq!(report.deferred, 1);
                assert_eq!(report.repaired, 0);
                assert_eq!(fs::read(profile_path(config)).unwrap(), before);
            }
            fs::write(profile_path(config), b"{broken profile").unwrap();
            assert_eq!(reconcile(cx, pool, config).deferred, 1);
            assert_eq!(fs::read(profile_path(config)).unwrap(), b"{broken profile");
            crate::write_json(&profile_path(config), &original, true).unwrap();
            let project_path = config.storage_root.join("projects/project/project.json");
            crate::write_json(
                &project_path,
                &json!({"slug": "project", "human_key": "/foreign-project"}),
                true,
            )
            .unwrap();
            let before = fs::read(&project_path).unwrap();
            assert_eq!(reconcile(cx, pool, config).deferred, 1);
            assert_eq!(fs::read(&project_path).unwrap(), before);
            assert_eq!(assert_profile_committed(config), original);
        });
    }

    #[test]
    fn heartbeat_only_changes_do_not_create_archive_commits() {
        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            let before = assert_profile_committed(config);
            let head = Repository::open(&config.storage_root)
                .unwrap()
                .head()
                .unwrap()
                .target();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE agents SET last_active_ts = 999999999 WHERE id = 101")
                .unwrap();
            drop(conn);
            let report = reconcile(cx, pool, config);
            assert_eq!(report.repaired, 0);
            assert_eq!(report.unchanged, 1);
            assert_eq!(assert_profile_committed(config), before);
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

    #[test]
    fn equivalent_archived_lifecycle_timestamps_preserve_the_live_ledger() {
        with_mailbox(|cx, pool, config, _| {
            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                pool,
                101,
                234_000_000,
            )))
            .unwrap();
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            let mut profile = assert_profile_committed(config);
            profile["inception_ts"] = json!("1970-01-01T00:00:01+00:00");
            profile["registered_ts"] = json!(1_000_000);
            profile["deregistered_at"] = json!("1970-01-01T01:03:54+01:00");
            crate::write_json(&profile_path(config), &profile, true).unwrap();
            crate::commit_paths_with_retry(
                &config.storage_root,
                config,
                "fixture: equivalent timestamps",
                &["projects/project/agents/BlueLake/profile.json"],
            )
            .unwrap();
            let report = reconcile(cx, pool, config);
            assert_eq!(report.repaired, 1);
            assert_eq!(report.deferred, 0);
            assert_eq!(
                assert_profile_committed(config)["deregistered_at"],
                timestamp(234_000_000).unwrap()
            );
        });
    }

    #[test]
    fn finite_rounds_retry_failures_without_starving_later_agents() {
        with_mailbox(|cx, pool, config, scratch| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 102..108 {
                conn.execute_sync("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(?, 101, ?, 'test', 'test', '', 1000000, 2000000)",
                    &[id.into(), format!("Agent{id}").into()]).unwrap();
            }
            drop(conn);
            let blocked = profile_path(config);
            fs::create_dir_all(&blocked).unwrap();
            let mut cursor = AgentReconcileCursor::default();
            let stop = AtomicBool::new(false);
            let first = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(first.deferred, 1);
            assert_eq!(first.repaired, MAX_REPAIRS_PER_BATCH);
            assert!(first.budget_exhausted);
            assert_eq!(cursor.after, 105);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(108, 101, 'Agent108', 'test', 'test', '', 1000000, 2000000)").unwrap();
            drop(conn);
            let second = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(second.repaired, 2);
            assert_eq!(cursor.after, 107);
            // Clearing this fixture's obstruction models repaired disk access.
            fs::rename(&blocked, scratch.join("retained-obstruction")).unwrap();
            let third = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(third.repaired, 2);
            assert_eq!(third.unchanged, 6);
            assert_eq!(third.deferred, 0);
            assert_profile_committed(config);
            stop.store(true, Ordering::Release);
            let stopped = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(stopped.scanned, 0);
            assert!(stopped.interrupted);
        });
    }

    #[test]
    fn foreign_and_query_only_mailboxes_cannot_authorize_profile_repairs() {
        with_mailbox(|cx, pool, config, scratch| {
            let readonly = DbPool::new_query_only(&mcp_agent_mail_db::DbPoolConfig {
                database_url: config.database_url.clone(),
                storage_root: Some(config.storage_root.clone()),
                min_connections: 1,
                max_connections: 1,
                ..Default::default()
            })
            .unwrap();
            let error = reconcile_agent_batch(
                cx,
                &readonly,
                config,
                &mut AgentReconcileCursor::default(),
                &AtomicBool::new(false),
            )
            .unwrap_err();
            assert!(error.contains("query-only snapshots"), "{error}");
            assert!(!profile_path(config).exists());
            let other_path = scratch.join("foreign.sqlite3");
            fs::write(&other_path, b"foreign source is unchanged").unwrap();
            let other = Config {
                database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&other_path),
                ..config.clone()
            };
            let error = reconcile_agent_batch(
                cx,
                pool,
                &other,
                &mut AgentReconcileCursor::default(),
                &AtomicBool::new(false),
            )
            .unwrap_err();
            assert!(
                error.contains("not the configured live database"),
                "{error}"
            );
            assert_eq!(
                fs::read(other_path).unwrap(),
                b"foreign source is unchanged"
            );
            assert!(!profile_path(config).exists());
        });
    }

    #[test]
    fn oversized_profiles_defer_without_archiving_tokens_or_losing_later_work() {
        with_mailbox(|cx, pool, config, _| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_sync(
                "UPDATE agents SET task_description = ? WHERE id = 101",
                &["x".repeat(MAX_PROFILE_BYTES + 1).into()],
            )
            .unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(102, 101, 'RedFox', 'test', 'test', '', 1000000, 2000000)").unwrap();
            drop(conn);
            let report = reconcile(cx, pool, config);
            assert_eq!(report.deferred, 1);
            assert_eq!(report.repaired, 1);
            assert!(!profile_path(config).exists());
            assert!(
                config
                    .storage_root
                    .join("projects/project/agents/RedFox/profile.json")
                    .exists()
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_profile_and_parent_never_modify_foreign_artifacts() {
        with_mailbox(|cx, pool, config, scratch| {
            let target = scratch.join("foreign-profile.json");
            fs::write(&target, b"foreign profile stays unchanged").unwrap();
            let path = profile_path(config);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert_eq!(reconcile(cx, pool, config).deferred, 1);
            assert_eq!(
                fs::read(&target).unwrap(),
                b"foreign profile stays unchanged"
            );
            fs::rename(&path, scratch.join("retained-profile-symlink")).unwrap();
            fs::rename(
                path.parent().unwrap(),
                scratch.join("retained-agent-directory"),
            )
            .unwrap();
            std::os::unix::fs::symlink(scratch, path.parent().unwrap()).unwrap();
            assert_eq!(reconcile(cx, pool, config).deferred, 1);
            assert!(!scratch.join("profile.json").exists());
            assert_eq!(
                fs::read(target).unwrap(),
                b"foreign profile stays unchanged"
            );
        });
    }

    #[test]
    fn promotion_refusal_preserves_profile_cursor_and_does_not_retain_a_writer() {
        use mcp_agent_mail_db::write_barrier::{
            DrainOutcome, acquire_promotion_barrier_draining, active_writer_count,
            begin_write_activity, try_acquire_promotion_barrier_if_idle,
        };
        use std::sync::mpsc;
        use std::time::Duration;

        with_mailbox(|cx, pool, config, _| {
            let source = read_source(cx, pool, 101).unwrap();
            for parent_writer in [false, true] {
                let parent = parent_writer.then(begin_write_activity);
                let (ready_tx, ready_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                let owner = std::thread::spawn(move || {
                    let gate = if parent_writer {
                        let (gate, result) = acquire_promotion_barrier_draining(Duration::ZERO);
                        assert!(matches!(
                            result,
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
                let mut cursor = AgentReconcileCursor {
                    source_identity: "previous round".into(),
                    after: 17,
                    ceiling: Some(101),
                    ..Default::default()
                };
                let result =
                    reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false));
                let writers = active_writer_count();
                let initialized = config.storage_root.join(".git").exists();
                drop(parent);
                let _ = release_tx.send(());
                assert!(
                    owner.join().unwrap().is_ok(),
                    "repair waited for promotion expiry"
                );
                assert!(result.unwrap_err().contains("admission contention"));
                assert_eq!(writers, usize::from(parent_writer));
                assert_eq!(active_writer_count(), 0);
                assert_eq!(cursor.source_identity, "previous round");
                assert_eq!((cursor.after, cursor.ceiling), (17, Some(101)));
                assert!(!initialized);
                assert!(!config.storage_root.join("projects").exists());
                assert_eq!(read_source(cx, pool, 101).unwrap(), source);
            }
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            assert_profile_committed(config);
        });
    }

    fn exercise_busy_fence(existing: bool) {
        use mcp_agent_mail_db::write_barrier::{
            active_writer_count, try_acquire_promotion_barrier_if_idle,
        };
        use std::sync::mpsc;
        use std::time::Duration;

        with_mailbox(|cx, pool, config, _| {
            if existing {
                assert_eq!(reconcile(cx, pool, config).repaired, 1);
                let mut profile = assert_profile_committed(config);
                profile["extension"] = json!("preserve lifecycle evidence");
                crate::write_json(&profile_path(config), &profile, true).unwrap();
            }
            crate::flush_async_commits();
            let source = read_source(cx, pool, 101).unwrap();
            let before = fs::read(profile_path(config)).ok();
            let token_path = config
                .storage_root
                .join(".git")
                .join(crate::ARCHIVE_EPOCH_FILE_NAME);
            let token = fs::read(&token_path).ok();
            let epoch = crate::archive_mutation_epoch();
            let active = crate::archive_mutations_active();
            let head = || {
                existing.then(|| {
                    Repository::open(&config.storage_root)
                        .unwrap()
                        .head()
                        .unwrap()
                        .target()
                })
            };
            let head_before = head();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let owner = std::thread::spawn(move || {
                crate::with_archive_snapshot_publication_fence(|| {
                    ready_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(10))
                })
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut cursor = AgentReconcileCursor::default();
            let report =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false));
            let held = crate::archive_publication_fence_holder().is_some();
            let writers = active_writer_count();
            let promotion = try_acquire_promotion_barrier_if_idle();
            let promotion_available = promotion.is_some();
            drop(promotion);
            let unchanged = fs::read(profile_path(config)).ok() == before
                && fs::read(&token_path).ok() == token
                && crate::archive_mutation_epoch() == epoch
                && crate::archive_mutations_active() == active
                && head() == head_before;
            let initialized = config.storage_root.join(".git").exists();
            let projects = config.storage_root.join("projects").exists();
            let _ = release_tx.send(());
            assert!(
                owner.join().unwrap().is_ok(),
                "repair waited for fence expiry"
            );
            let report = report.unwrap();
            assert_eq!(
                (report.scanned, report.deferred, report.repaired),
                (1, 1, 0)
            );
            assert!(held && unchanged && promotion_available);
            assert_eq!(writers, 0);
            assert_eq!((initialized, projects), (existing, existing));
            assert_eq!(read_source(cx, pool, 101).unwrap(), source);
            assert!(
                cursor.ceiling.is_none(),
                "the deferred finite round completed"
            );

            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                pool,
                101,
                234_567_891,
            )))
            .unwrap();
            let latest = read_source(cx, pool, 101).unwrap();
            let resumed =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!((resumed.repaired, resumed.deferred), (1, 0));
            let profile = assert_profile_committed(config);
            assert_eq!(profile["deregistered_at"], timestamp(234_567_891).unwrap());
            assert_eq!(profile["contact_policy"], "block_all");
            if existing {
                assert_eq!(profile["extension"], "preserve lifecycle evidence");
            }
            assert_eq!(read_source(cx, pool, 101).unwrap(), latest);
            assert_eq!(active_writer_count(), 0);
            crate::flush_async_commits();
        });
    }

    #[test]
    fn busy_fence_preserves_existing_profiles_until_the_live_tombstone_can_repair() {
        exercise_busy_fence(true);
    }

    #[test]
    fn busy_fence_cannot_initialize_a_missing_profile_archive() {
        exercise_busy_fence(false);
    }

    fn during_native_mutation<T>(config: &Config, observe: impl FnOnce() -> T) -> T {
        use std::sync::mpsc;
        use std::time::Duration;

        let root = config.storage_root.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let owner = std::thread::spawn(move || {
            // An actual mutation window keeps the native fence and active
            // epoch owned throughout the observation. A global quiet-epoch
            // shortcut would reproduce the incumbent's unnecessary deferral.
            let _mutation = crate::ArchiveMutationGuard::begin_at(&root);
            ready_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(10))
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = observe();
        let still_owned = crate::archive_publication_fence_holder().is_some();
        let _ = release_tx.send(());
        assert!(
            owner.join().unwrap().is_ok(),
            "profile observation waited for publication ownership to expire"
        );
        assert!(
            still_owned,
            "observation must complete while the fence is held"
        );
        result
    }

    #[test]
    fn complete_profile_advances_during_unrelated_publication_without_touching_staged_evidence() {
        use mcp_agent_mail_db::write_barrier::{
            active_writer_count, try_acquire_promotion_barrier_if_idle,
        };

        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            crate::flush_async_commits();
            let repo = Repository::open(&config.storage_root).unwrap();
            let staged = config.storage_root.join("operator-evidence.txt");
            fs::write(&staged, b"private staged evidence").unwrap();
            let mut index = repo.index().unwrap();
            index.add_path(Path::new("operator-evidence.txt")).unwrap();
            index.write().unwrap();
            let index_before = fs::read(repo.path().join("index")).unwrap();
            let profile_before = fs::read(profile_path(config)).unwrap();
            let head_before = repo.head().unwrap().target();
            // An ordinary activity flush is allowed by the same merge rules
            // as guarded reconciliation and does not create new repair debt.
            PROFILE_OBSERVATION_AFTER_PREPARE.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(|conn| {
                    conn.execute_raw("UPDATE agents SET last_active_ts = 3000000 WHERE id = 101")
                        .unwrap();
                }));
            });
            let mut cursor = AgentReconcileCursor::default();
            let report = during_native_mutation(config, || {
                let epoch = crate::archive_mutation_epoch();
                let active = crate::archive_mutations_active();
                let token_path = repo.path().join(crate::ARCHIVE_EPOCH_FILE_NAME);
                let token = fs::read(&token_path).unwrap();
                let report =
                    reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                        .unwrap();
                assert_eq!(crate::archive_mutation_epoch(), epoch);
                assert_eq!(crate::archive_mutations_active(), active);
                assert!(active > 0);
                assert_eq!(fs::read(&token_path).unwrap(), token);
                assert_eq!(repo.head().unwrap().target(), head_before);
                assert_eq!(fs::read(profile_path(config)).unwrap(), profile_before);
                assert_eq!(fs::read(repo.path().join("index")).unwrap(), index_before);
                assert_eq!(active_writer_count(), 0);
                let promotion = try_acquire_promotion_barrier_if_idle();
                assert!(
                    promotion.is_some(),
                    "read-only progress retained a source lease"
                );
                drop(promotion);
                report
            });
            assert_eq!(
                (
                    report.scanned,
                    report.unchanged,
                    report.repaired,
                    report.deferred,
                    report.retry_len
                ),
                (1, 1, 0, 0, 0)
            );
            assert_eq!((cursor.after, cursor.ceiling), (101, None));
            assert_eq!(fs::read(staged).unwrap(), b"private staged evidence");
            assert_profile_committed(config);
        });
    }

    #[test]
    fn complete_profile_observation_rejects_lifecycle_working_and_head_races() {
        if isolate_admission_test() {
            return;
        }
        // Mutations happen only at the real post-observation boundary. The
        // DB, native fence, working files and Git objects remain real.
        for race in 0..3 {
            with_mailbox(|cx, pool, config, _| {
                assert_eq!(reconcile(cx, pool, config).repaired, 1);
                crate::flush_async_commits();
                let repo = Repository::open(&config.storage_root).unwrap();
                let head = repo.head().unwrap().peel_to_commit().unwrap();
                let head_id = head.id();
                // Recovery-state checkpoints can add commits that leave these
                // managed entries unchanged. Moving to an arbitrary parent is
                // therefore not a profile race. Construct a real committed
                // tree without the managed profile, keeping working files and
                // the shared index untouched.
                let mut missing_profile = git2::Index::new_ext(repo.object_format()).unwrap();
                missing_profile.read_tree(&head.tree().unwrap()).unwrap();
                missing_profile
                    .remove_path(Path::new("projects/project/agents/BlueLake/profile.json"))
                    .unwrap();
                let missing_tree_id = missing_profile.write_tree_to(&repo).unwrap();
                let missing_tree = repo.find_tree(missing_tree_id).unwrap();
                let changed_head = repo
                    .commit(
                        None,
                        &head.author(),
                        &head.committer(),
                        "test: concurrent HEAD loses the managed profile",
                        &missing_tree,
                        &[&head],
                    )
                    .unwrap();
                assert!(
                    missing_tree
                        .get_path(Path::new("projects/project/agents/BlueLake/profile.json"))
                        .is_err()
                );
                let path = profile_path(config);
                let root = config.storage_root.clone();
                let before = fs::read(&path).unwrap();
                let mut changed: Value = serde_json::from_slice(&before).unwrap();
                changed["extension"] = json!("retain concurrent working evidence");
                let changed_bytes = serde_json::to_vec_pretty(&changed).unwrap();
                let hook_bytes = changed_bytes.clone();
                let hook_path = path.clone();
                PROFILE_OBSERVATION_AFTER_PREPARE.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move |conn| match race {
                        0 => {
                            conn.execute_raw(
                                "UPDATE agents SET retired_at = 123456789 WHERE id = 101",
                            )
                            .unwrap();
                        }
                        1 => fs::write(&hook_path, &hook_bytes).unwrap(),
                        2 => Repository::open(&root)
                            .unwrap()
                            .set_head_detached(changed_head)
                            .unwrap(),
                        _ => unreachable!(),
                    }));
                });
                let mut cursor = AgentReconcileCursor::default();
                let report = during_native_mutation(config, || {
                    let epoch = crate::archive_mutation_epoch();
                    let report = reconcile_agent_batch(
                        cx,
                        pool,
                        config,
                        &mut cursor,
                        &AtomicBool::new(false),
                    )
                    .unwrap();
                    assert_eq!(crate::archive_mutation_epoch(), epoch);
                    report
                });
                assert_eq!(
                    (
                        report.scanned,
                        report.unchanged,
                        report.repaired,
                        report.deferred_transient,
                        report.retry_len
                    ),
                    (1, 0, 0, 1, 1),
                    "race {race}: {report:?}"
                );
                assert_eq!(
                    fs::read(&path).unwrap(),
                    if race == 1 { changed_bytes } else { before },
                    "a refused optimistic observation must not replace evidence"
                );
                if race == 2 {
                    // Keep the deliberate HEAD change's evidence, then restore
                    // the original committed generation for guarded retry.
                    repo.set_head_detached(head_id).unwrap();
                }
                let resumed =
                    reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                        .unwrap();
                assert_eq!((resumed.deferred, resumed.retry_len), (0, 0));
                assert_eq!(resumed.repaired, usize::from(race != 2));
                let profile = assert_profile_committed(config);
                if race == 0 {
                    assert_eq!(profile["retired_at"], timestamp(123_456_789).unwrap());
                } else if race == 1 {
                    assert_eq!(profile["extension"], "retain concurrent working evidence");
                }
            });
        }
    }

    #[test]
    fn changed_complete_observation_rebuilds_source_and_extension_plan_in_the_same_call() {
        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            crate::flush_async_commits();
            let path = profile_path(config);
            let mut changed = assert_profile_committed(config);
            changed["extension"] = json!("retain new working extension");
            let changed_bytes = serde_json::to_vec_pretty(&changed).unwrap();
            PROFILE_OBSERVATION_AFTER_PREPARE.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |conn| {
                    conn.execute_raw("UPDATE agents SET retired_at = 123456789 WHERE id = 101")
                        .unwrap();
                    fs::write(&path, &changed_bytes).unwrap();
                }));
            });
            let report = reconcile(cx, pool, config);
            assert_eq!(
                (
                    report.unchanged,
                    report.repaired,
                    report.deferred,
                    report.retry_len
                ),
                (0, 1, 0, 0)
            );
            let profile = assert_profile_committed(config);
            assert_eq!(profile["retired_at"], timestamp(123_456_789).unwrap());
            assert_eq!(profile["extension"], "retain new working extension");
        });
    }

    #[test]
    fn unrelated_head_publication_does_not_invalidate_complete_managed_profiles() {
        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            crate::flush_async_commits();
            let before = fs::read(profile_path(config)).unwrap();
            let repo = Repository::open(&config.storage_root).unwrap();
            let head_before = repo.head().unwrap().target();
            let other_config = config.clone();
            PROFILE_OBSERVATION_AFTER_PREPARE.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |_| {
                    let path = other_config.storage_root.join("unrelated-publication.json");
                    crate::atomic_write_bytes(&path, b"{\"other\":true}", true).unwrap();
                    crate::commit_paths_with_retry(
                        &other_config.storage_root,
                        &other_config,
                        "test: unrelated publication during profile observation",
                        &["unrelated-publication.json"],
                    )
                    .unwrap();
                }));
            });
            let report = reconcile(cx, pool, config);
            assert_eq!(
                (
                    report.unchanged,
                    report.repaired,
                    report.deferred,
                    report.retry_len
                ),
                (1, 0, 0, 0)
            );
            assert_ne!(repo.head().unwrap().target(), head_before);
            assert_eq!(fs::read(profile_path(config)).unwrap(), before);
            assert_profile_committed(config);
            let tree = repo.head().unwrap().peel_to_tree().unwrap();
            let entry = tree
                .get_path(Path::new("unrelated-publication.json"))
                .unwrap();
            assert_eq!(
                repo.find_blob(entry.id()).unwrap().content(),
                b"{\"other\":true}"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn complete_profile_observation_rejects_project_root_replaced_with_a_symlink() {
        with_mailbox(|cx, pool, config, scratch| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            crate::flush_async_commits();
            let root = config.storage_root.join("projects/project");
            let retained = scratch.join("retained-project-root");
            let before = fs::read(profile_path(config)).unwrap();
            let hook_root = root.clone();
            let hook_retained = retained.clone();
            PROFILE_OBSERVATION_AFTER_PREPARE.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |_| {
                    fs::rename(&hook_root, &hook_retained).unwrap();
                    std::os::unix::fs::symlink(&hook_retained, &hook_root).unwrap();
                }));
            });
            let report = during_native_mutation(config, || reconcile(cx, pool, config));
            assert_eq!(
                (report.unchanged, report.repaired, report.deferred),
                (0, 0, 1)
            );
            assert_eq!(
                fs::read(retained.join("agents/BlueLake/profile.json")).unwrap(),
                before
            );
            assert!(fs::symlink_metadata(root).unwrap().file_type().is_symlink());
        });
    }

    #[test]
    fn exhausted_source_pool_does_not_pin_archive_publication_and_reads_latest_lifecycle() {
        use std::sync::mpsc;
        use std::time::Duration;

        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            crate::flush_async_commits();
            let original = read_source(cx, pool, 101).unwrap();
            let before = fs::read(profile_path(config)).unwrap();
            // The fixture has exactly one connection. Retaining it forces the
            // real repair checkout to wait while another publisher proceeds.
            let held = outcome(block_on(pool.acquire(cx))).unwrap();
            let (pending_tx, pending_rx) = mpsc::channel();
            let (published_tx, published_rx) = mpsc::channel();
            let probe = config.storage_root.join("publisher-progress.json");
            let (pending, progressed, updated, published, repaired) = std::thread::scope(|scope| {
                let repair = scope.spawn(|| {
                    CHECKOUT_PENDING.with(|hook| *hook.borrow_mut() = Some(pending_tx));
                    let _activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
                    reconcile_agent(cx, pool, config, &original, &AtomicBool::new(false))
                });
                let pending = pending_rx.recv_timeout(Duration::from_secs(5));
                let publisher = scope.spawn(|| {
                    let result = crate::atomic_write_bytes(&probe, b"published", true);
                    let _ = published_tx.send(());
                    result
                });
                let progressed = published_rx.recv_timeout(Duration::from_secs(5));
                // Change the live lifecycle after repair began waiting.
                // The pre-checkout change must not reuse `original` here.
                let updated =
                    held.execute_raw("UPDATE agents SET retired_at = 123456789 WHERE id = 101");
                let unchanged_while_waiting = fs::read(profile_path(config)).unwrap() == before;
                // Release before assertions/joins, including when a
                // regression left the publisher blocked behind repair.
                drop(held);
                (
                    pending,
                    (progressed, unchanged_while_waiting),
                    updated,
                    publisher.join(),
                    repair.join(),
                )
            });
            assert!(
                pending.is_ok(),
                "repair never reached an exhausted-pool wait"
            );
            assert!(
                progressed.0.is_ok(),
                "repair retained the archive fence while waiting for pool capacity"
            );
            assert!(
                progressed.1,
                "repair published before its fresh source read"
            );
            updated.unwrap();
            published.unwrap().unwrap();
            assert!(repaired.unwrap().unwrap());
            assert_eq!(fs::read(probe).unwrap(), b"published");
            let profile = assert_profile_committed(config);
            assert_eq!(profile["retired_at"], timestamp(123_456_789).unwrap());
            assert_eq!(profile["name"], original.profile["name"]);
            assert_eq!(reconcile(cx, pool, config).unchanged, 1);
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    #[test]
    fn busy_project_does_not_strand_other_tombstones_and_revisits_latest_lifecycle() {
        with_mailbox(|cx, pool, config, scratch| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            let mut profile = assert_profile_committed(config);
            profile["extension"] = json!({"keep": true});
            crate::write_json(&profile_path(config), &profile, true).unwrap();
            let before = fs::read(profile_path(config)).unwrap();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(102, 'other', '/other', 1)").unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(102, 102, 'GreenStone', 'test', 'test', 1000000, 2000000)").unwrap();
            drop(conn);
            outcome(block_on(mcp_agent_mail_db::queries::set_agent_retired_at(
                cx,
                pool,
                101,
                Some(123_456_789),
            )))
            .unwrap();
            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                pool,
                102,
                234_567_890,
            )))
            .unwrap();
            let original = read_source(cx, pool, 101).unwrap();
            let other = read_source(cx, pool, 102).unwrap();
            let archive = crate::open_archive(config, "project").unwrap().unwrap();
            crate::flush_async_commits();
            let process = crate::archive_process_lock(&archive).unwrap();
            let held = process.lock().unwrap();
            let mut cursor = AgentReconcileCursor::default();
            let report =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!(
                (report.scanned, report.deferred, report.repaired),
                (2, 1, 1)
            );
            assert_eq!(fs::read(profile_path(config)).unwrap(), before);
            assert_eq!(read_source(cx, pool, 101).unwrap(), original);
            assert_eq!(read_source(cx, pool, 102).unwrap(), other);
            assert!(cursor.ceiling.is_none());
            assert!(matches!(
                process.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            let relative = "projects/other/agents/GreenStone/profile.json";
            let repo = Repository::open(&config.storage_root).unwrap();
            let tree = head_tree(&repo).unwrap().unwrap();
            let committed = committed_artifact(&repo, Some(&tree), relative)
                .unwrap()
                .unwrap();
            assert_eq!(
                committed.value["deregistered_at"],
                timestamp(234_567_890).unwrap()
            );
            assert_eq!(
                committed.bytes,
                fs::read(config.storage_root.join(relative)).unwrap()
            );
            drop(tree);
            drop(repo);

            // The deferred retirement has since become permanent deregistration.
            // Resuming the original cursor must observe that newer live ledger.
            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                pool,
                101,
                345_678_901,
            )))
            .unwrap();
            let latest = read_source(cx, pool, 101).unwrap();
            drop(held);
            let resumed =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!(
                (resumed.repaired, resumed.unchanged, resumed.deferred),
                (1, 1, 0)
            );
            let profile = assert_profile_committed(config);
            assert_eq!(profile["deregistered_at"], timestamp(345_678_901).unwrap());
            assert_eq!(profile["extension"], json!({"keep": true}));
            assert_eq!(read_source(cx, pool, 101).unwrap(), latest);
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
            let restored_path = scratch.join("both-tombstones.sqlite3");
            mcp_agent_mail_db::reconstruct::reconstruct_from_archive(
                &restored_path,
                &config.storage_root,
            )
            .unwrap();
            let restored =
                mcp_agent_mail_db::DbConn::open_file(restored_path.to_string_lossy()).unwrap();
            let rows = restored.query_sync("SELECT a.name, d.deregistered_at FROM agents a JOIN agent_deregistrations d ON d.agent_id=a.id ORDER BY a.name", &[]).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].get_named::<String>("name").unwrap(), "BlueLake");
            assert_eq!(
                rows[0].get_named::<i64>("deregistered_at").unwrap(),
                345_678_901
            );
            assert_eq!(
                rows[1].get_named::<i64>("deregistered_at").unwrap(),
                234_567_890
            );
        });
    }

    #[test]
    fn cancelled_profile_publication_keeps_evidence_and_the_unconsumed_cursor() {
        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            outcome(block_on(mcp_agent_mail_db::queries::set_agent_retired_at(
                cx,
                pool,
                101,
                Some(123_456_789),
            )))
            .unwrap();
            let source = read_source(cx, pool, 101).unwrap();
            let archive = crate::open_archive(config, "project").unwrap().unwrap();
            crate::flush_async_commits();
            let before = fs::read(profile_path(config)).unwrap();
            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().target();
            let stop = AtomicBool::new(true);
            assert!(
                matches!(publish_profile(cx, &archive, config, &source, &stop),
                Err(StorageError::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted)
            );
            let mut cursor = AgentReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                after: 100,
                ceiling: Some(101),
                ..Default::default()
            };
            let result = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert!(result.interrupted);
            assert_eq!(result.scanned, 0);
            assert_eq!((cursor.after, cursor.ceiling), (100, Some(101)));
            assert_eq!(fs::read(profile_path(config)).unwrap(), before);
            assert_eq!(repo.head().unwrap().target(), head);
            assert_eq!(read_source(cx, pool, 101).unwrap(), source);
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
            stop.store(false, Ordering::Release);
            assert_eq!(
                reconcile_agent_batch(cx, pool, config, &mut cursor, &stop)
                    .unwrap()
                    .repaired,
                1
            );
            assert_eq!(
                assert_profile_committed(config)["retired_at"],
                timestamp(123_456_789).unwrap()
            );
        });
    }

    #[test]
    fn failed_git_publication_retries_current_lifecycle_without_losing_extensions() {
        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            let mut profile = assert_profile_committed(config);
            profile["extension"] = json!("survives failed publication");
            crate::write_json(&profile_path(config), &profile, true).unwrap();
            outcome(block_on(mcp_agent_mail_db::queries::set_agent_retired_at(
                cx,
                pool,
                101,
                Some(123_456_789),
            )))
            .unwrap();
            let source = read_source(cx, pool, 101).unwrap();
            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().target();
            let mut invalid_author = config.clone();
            invalid_author.git_author_name = "invalid\0author".into();
            let mut cursor = AgentReconcileCursor::default();
            let failed = reconcile_agent_batch(
                cx,
                pool,
                &invalid_author,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!((failed.repaired, failed.deferred), (0, 1));
            assert_eq!(repo.head().unwrap().target(), head);
            assert_eq!(read_source(cx, pool, 101).unwrap(), source);
            assert_eq!(
                read_artifact(&profile_path(config)).unwrap().unwrap().value["retired_at"],
                timestamp(123_456_789).unwrap()
            );
            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                pool,
                101,
                345_678_901,
            )))
            .unwrap();
            let latest = read_source(cx, pool, 101).unwrap();
            let resumed =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!((resumed.repaired, resumed.deferred), (1, 0));
            let profile = assert_profile_committed(config);
            assert_eq!(profile["deregistered_at"], timestamp(345_678_901).unwrap());
            assert_eq!(profile["extension"], "survives failed publication");
            assert_eq!(read_source(cx, pool, 101).unwrap(), latest);
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    #[test]
    fn transient_profile_retry_repairs_latest_tombstone_before_roster_wraparound() {
        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            let before = fs::read(profile_path(config)).unwrap();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(102, 'other', '/other', 1)").unwrap();
            for id in 102..182 {
                conn.execute_sync(
                    "INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(?, 102, ?, 'test', 'test', '', 1000000, 2000000)",
                    &[id.into(), format!("Agent{id}").into()],
                ).unwrap();
            }
            drop(conn);
            outcome(block_on(mcp_agent_mail_db::queries::set_agent_retired_at(
                cx,
                pool,
                101,
                Some(123_456_789),
            )))
            .unwrap();
            let archive = crate::open_archive(config, "project").unwrap().unwrap();
            crate::flush_async_commits();
            let process = crate::archive_process_lock(&archive).unwrap();
            let held = process.lock().unwrap();
            let mut cursor = AgentReconcileCursor::default();
            let stop = AtomicBool::new(false);
            let first = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(
                (first.deferred_transient, first.retry_len, first.repaired),
                (1, 1, 4)
            );
            assert_eq!(cursor.after, 105);
            assert_eq!(cursor.ceiling, Some(181));
            assert_eq!(fs::read(profile_path(config)).unwrap(), before);
            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                pool,
                101,
                345_678_901,
            )))
            .unwrap();
            let latest = read_source(cx, pool, 101).unwrap();
            drop(held);
            let resumed = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(
                (resumed.repaired, resumed.deferred, resumed.retry_len),
                (4, 0, 0)
            );
            assert!(
                cursor.after > 105 && cursor.after < 181,
                "history must also advance without wrapping"
            );
            assert_eq!(cursor.ceiling, Some(181));
            let profile = assert_profile_committed(config);
            assert_eq!(profile["deregistered_at"], timestamp(345_678_901).unwrap());
            assert_eq!(profile["contact_policy"], "block_all");
            assert_eq!(read_source(cx, pool, 101).unwrap(), latest);
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    #[test]
    fn gh383_cooling_roster_page_advances_without_consuming_debt() {
        with_mailbox(|cx, pool, config, _| {
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 102_i64..=133 {
                conn.execute_sync(
                    "INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(?, 101, ?, 'test', 'test', 'coordination', 1000000, 2000000)",
                    &[id.into(), format!("Agent{id}").into()],
                )
                .unwrap();
            }
            drop(conn);
            let future = Instant::now() + std::time::Duration::from_secs(60);
            let mut cursor = AgentReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ..Default::default()
            };
            for id in 101..133 {
                cursor.retries.defer(id, future);
            }
            let stop = AtomicBool::new(false);
            let cooling = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(
                (cooling.scanned, cooling.repaired, cooling.retry_len),
                (0, 0, 32)
            );
            assert!(cooling.scan_advanced && cooling.budget_exhausted);
            assert_eq!((cursor.after, cursor.ceiling), (132, Some(133)));
            assert_eq!(cursor.next_retry_at(), Some(future));
            assert!(!profile_path(config).exists());

            let tail = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((tail.scanned, tail.repaired, tail.retry_len), (1, 1, 32));
            assert!(!tail.budget_exhausted);
            assert_eq!(cursor.next_retry_at(), Some(future));
            assert_eq!((cursor.after, cursor.ceiling), (133, None));
            assert!(
                !profile_path(config).exists(),
                "cooling ID was retried early"
            );
            let relative = "projects/project/agents/Agent133/profile.json";
            let bytes = fs::read(config.storage_root.join(relative)).unwrap();
            let profile: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(profile["name"], "Agent133");
            let repo = Repository::open(&config.storage_root).unwrap();
            let tree = repo.head().unwrap().peel_to_tree().unwrap();
            let entry = tree.get_path(Path::new(relative)).unwrap();
            assert_eq!(repo.find_blob(entry.id()).unwrap().content(), bytes);
        });
    }

    #[test]
    fn gh383_long_roster_round_rests_without_delaying_retries() {
        with_mailbox(|cx, pool, config, _| {
            let add_agent = |id: i64| {
                let conn = outcome(block_on(pool.acquire(cx))).unwrap();
                conn.execute_sync(
                    "INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(?, 101, ?, 'test', 'test', 'coordination', 1000000, 2000000)",
                    &[id.into(), format!("Agent{id}").into()],
                )
                .unwrap();
            };
            let is_archived = |id: i64| {
                config
                    .storage_root
                    .join(format!("projects/project/agents/Agent{id}/profile.json"))
                    .exists()
            };
            let stop = AtomicBool::new(false);
            let started = Instant::now()
                .checked_sub(std::time::Duration::from_secs(100))
                .expect("the host has been up for 100 seconds");
            // The last page of a round that began 100 seconds ago.
            let mut cursor = AgentReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ceiling: Some(101),
                ..Default::default()
            };
            cursor.pace.begin(started);
            let last = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((last.scanned, last.repaired), (1, 1), "{last:?}");
            assert_eq!(cursor.ceiling, None);
            assert!(cursor.pace.resting(Instant::now()));

            // While the roster rests, a known failure is still repaired.
            add_agent(102);
            add_agent(103);
            cursor.retries.defer(103, Instant::now());
            let resting = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((resting.scanned, resting.repaired), (1, 1), "{resting:?}");
            assert!(!resting.budget_exhausted, "{resting:?}");
            assert_eq!((cursor.after, cursor.ceiling), (101, None));
            assert!(is_archived(103) && !is_archived(102));

            // A six-second round earns 72 seconds of rest, which are over.
            cursor.pace.begin(started);
            cursor
                .pace
                .finish(started + std::time::Duration::from_secs(6));
            let resumed = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(
                (resumed.scanned, resumed.repaired),
                (3, 1),
                "the next round starts at the first agent: {resumed:?}"
            );
            assert!(is_archived(102));
            assert!(
                !cursor.pace.resting(Instant::now()),
                "a short round keeps the ordinary minute"
            );
        });
    }

    #[test]
    fn full_retry_queue_does_not_advance_past_unadmitted_roster_work() {
        with_mailbox(|cx, pool, config, _| {
            let mut cursor = AgentReconcileCursor {
                source_identity: pool.sqlite_identity_key(),
                ..Default::default()
            };
            let future = Instant::now() + std::time::Duration::from_secs(3600);
            for id in 10_000..11_024 {
                cursor.retries.defer(id, future);
            }
            assert!(!cursor.has_retry_capacity());
            assert_eq!(cursor.next_retry_at(), Some(future));
            let stop = AtomicBool::new(false);
            let report = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!((report.scanned, report.retry_len), (0, 1024));
            assert!(report.budget_exhausted);
            assert_eq!((cursor.after, cursor.ceiling), (0, Some(101)));
            assert!(!report.scan_advanced);
            assert_eq!(cursor.next_retry_at(), Some(future));
            assert!(!profile_path(config).exists());
            stop.store(true, Ordering::Release);
            let cancelled = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert!(cancelled.interrupted);
            assert_eq!(cancelled.retry_len, 1024);
            assert_eq!(cursor.after, 0);
            cursor.retries.forget(10_000);
            assert!(cursor.has_retry_capacity());
            stop.store(false, Ordering::Release);
            let resumed = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
            assert_eq!(resumed.repaired, 1);
            assert_eq!(resumed.retry_len, 1023);
            assert_profile_committed(config);
        });
    }

    const CONFLICT_DEREGISTERED_AT: i64 = 234_567_891;

    fn conflict_checkpoint_path(scratch: &Path) -> std::path::PathBuf {
        let mut paths = fs::read_dir(scratch)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with(".am-agent-reconcile-") && name.ends_with(".json")
                    })
            })
            .collect::<Vec<_>>();
        assert_eq!(paths.len(), 1, "exactly one durable agent checkpoint");
        paths.pop().unwrap()
    }

    fn checkpoint_file_identity(file: &fs::File) -> String {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata().unwrap();
            format!("{}:{}", metadata.dev(), metadata.ino())
        }
        #[cfg(windows)]
        {
            format!(
                "{:?}",
                mcp_agent_mail_core::disk::windows_file_identity(file).unwrap()
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            format!("{:?}", file.metadata().unwrap().created().unwrap())
        }
    }

    fn assert_checkpoint_unchanged(path: &Path, pinned: &fs::File, bytes: &[u8]) {
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(
            checkpoint_file_identity(&fs::File::open(path).unwrap()),
            checkpoint_file_identity(pinned),
            "unchanged scheduling must not replace its durable checkpoint"
        );
    }

    fn install_deregistration_conflict(cx: &Cx, pool: &DbPool, config: &Config) -> Value {
        assert_eq!(reconcile(cx, pool, config).repaired, 1);
        let mut profile = assert_profile_committed(config);
        profile["deregistered_at"] = json!(timestamp(CONFLICT_DEREGISTERED_AT).unwrap());
        profile["extension"] = json!({"evidence": "retain archived deregistration"});
        crate::write_json(&profile_path(config), &profile, true).unwrap();
        crate::commit_paths_with_retry(
            &config.storage_root,
            config,
            "fixture: preserve conflicting deregistration",
            &["projects/project/agents/BlueLake/profile.json"],
        )
        .unwrap();
        crate::flush_async_commits();
        assert_eq!(assert_profile_committed(config), profile);
        profile
    }

    fn assert_single_conflict_round(
        cx: &Cx,
        pool: &DbPool,
        config: &Config,
        cursor: &mut AgentReconcileCursor,
        newly_observed: bool,
    ) {
        let report =
            reconcile_agent_batch(cx, pool, config, cursor, &AtomicBool::new(false)).unwrap();
        assert_eq!(report.scanned, 1);
        assert_eq!(report.deferred, usize::from(newly_observed));
        assert_eq!(report.suppressed_conflicts, usize::from(!newly_observed));
        assert_eq!(
            (report.repaired, report.unchanged, report.deferred_transient),
            (0, 0, 0)
        );
        assert_eq!((report.retry_len, report.conflict_len), (0, 1));
        assert_eq!(report.conflict_evicted, 0);
        assert!(!report.budget_exhausted);
        assert_eq!(cursor.ceiling, None);
    }

    #[test]
    fn unchanged_conflicts_and_checkpoint_are_stable_across_316_finite_roster_rounds() {
        with_mailbox(|cx, pool, config, scratch| {
            install_deregistration_conflict(cx, pool, config);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 102_i64..110 {
                conn.execute_sync(
                    "INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(?, 101, ?, 'test', 'test', 'coordination', 1000000, 2000000)",
                    &[id.into(), format!("Agent{id}").into()],
                )
                .unwrap();
            }
            drop(conn);

            let sources = (101..110)
                .map(|id| read_source(cx, pool, id).unwrap())
                .collect::<Vec<_>>();
            let mut evidence = Vec::new();
            for source in &sources {
                let name = source.profile["name"].as_str().unwrap();
                let relative = format!("projects/project/agents/{name}/profile.json");
                let path = config.storage_root.join(&relative);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let mut profile = source.profile.clone();
                profile["deregistered_at"] = json!(timestamp(CONFLICT_DEREGISTERED_AT).unwrap());
                profile["extension"] = json!({"evidence": "retain archived deregistration"});
                crate::write_json(&path, &profile, true).unwrap();
                evidence.push((relative, fs::read(&path).unwrap()));
            }
            let paths = evidence
                .iter()
                .map(|(relative, _)| relative.as_str())
                .collect::<Vec<_>>();
            crate::commit_paths_with_retry(
                &config.storage_root,
                config,
                "fixture: nine conflicting profiles",
                &paths,
            )
            .unwrap();
            crate::flush_async_commits();
            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().target();
            let epoch = crate::archive_mutation_epoch();
            let mut cursor = AgentReconcileCursor::default();
            let stop = AtomicBool::new(false);
            let started = Instant::now();
            let mut deferred = 0;
            let mut suppressed = 0;
            let mut scanned = 0;
            let mut saved_checkpoint: Option<(std::path::PathBuf, fs::File, Vec<u8>)> = None;
            for round in 0..316 {
                let report = cursor
                    .reconcile_checkpointed(cx, pool, config, &stop)
                    .unwrap();
                assert_eq!(report.scanned, 9, "finite round {round}");
                assert_eq!(report.deferred, if round == 0 { 9 } else { 0 });
                assert_eq!(report.suppressed_conflicts, if round == 0 { 0 } else { 9 });
                assert_eq!(
                    (report.repaired, report.unchanged, report.deferred_transient),
                    (0, 0, 0)
                );
                assert_eq!((report.retry_len, report.conflict_len), (0, 9));
                assert_eq!(report.conflict_evicted, 0);
                assert!(!report.budget_exhausted);
                assert_eq!(cursor.ceiling, None);
                deferred += report.deferred;
                suppressed += report.suppressed_conflicts;
                scanned += report.scanned;
                if let Some((path, pinned, bytes)) = &saved_checkpoint {
                    assert_checkpoint_unchanged(path, pinned, bytes);
                } else {
                    let path = conflict_checkpoint_path(scratch);
                    let bytes = fs::read(&path).unwrap();
                    let saved: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(saved["conflicts"].as_array().unwrap().len(), 9);
                    assert!(saved["retries"].as_array().unwrap().is_empty());
                    // Keep the original inode/file ID alive through every
                    // later pass, so replacement cannot hide behind reuse.
                    let pinned = fs::File::open(&path).unwrap();
                    saved_checkpoint = Some((path, pinned, bytes));
                }
            }
            let elapsed_ms = started.elapsed().as_millis();
            assert_eq!((scanned, deferred, suppressed), (2_844, 9, 2_835));
            assert_eq!(crate::archive_mutation_epoch(), epoch);
            assert_eq!(repo.head().unwrap().target(), head);
            let tree = repo.head().unwrap().peel_to_tree().unwrap();
            for (relative, bytes) in &evidence {
                assert_eq!(
                    fs::read(config.storage_root.join(relative)).unwrap(),
                    *bytes
                );
                let entry = tree.get_path(Path::new(relative)).unwrap();
                assert_eq!(repo.find_blob(entry.id()).unwrap().content(), bytes);
            }
            for source in &sources {
                assert_eq!(&read_source(cx, pool, source.id).unwrap(), source);
            }
            eprintln!(
                "nine checkpointed conflicts over 316 rounds: scanned={scanned}, deferred={deferred}, suppressed={suppressed}, publication_epoch_delta=0, checkpoint_replacements_after_first=0, elapsed_ms={elapsed_ms}"
            );

            let (checkpoint_path, first_checkpoint, first_bytes) = saved_checkpoint.unwrap();
            let first_saved: Value = serde_json::from_slice(&first_bytes).unwrap();
            let first_fingerprint = first_saved["conflicts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == 101)
                .unwrap()["fingerprint"]
                .clone();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw(
                "UPDATE agents SET program = 'checkpoint-latest-program' WHERE id = 101",
            )
            .unwrap();
            drop(conn);
            let changed = cursor
                .reconcile_checkpointed(cx, pool, config, &stop)
                .unwrap();
            assert_eq!(
                (
                    changed.deferred,
                    changed.suppressed_conflicts,
                    changed.repaired
                ),
                (1, 8, 0)
            );
            assert_eq!(changed.conflict_len, 9);
            let changed_bytes = fs::read(&checkpoint_path).unwrap();
            let changed_saved: Value = serde_json::from_slice(&changed_bytes).unwrap();
            let changed_fingerprint = &changed_saved["conflicts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == 101)
                .unwrap()["fingerprint"];
            assert_ne!(changed_fingerprint, &first_fingerprint);
            let changed_checkpoint = fs::File::open(&checkpoint_path).unwrap();
            assert_ne!(
                checkpoint_file_identity(&changed_checkpoint),
                checkpoint_file_identity(&first_checkpoint)
            );
            assert_eq!(repo.head().unwrap().target(), head);
            for (relative, bytes) in &evidence {
                assert_eq!(
                    fs::read(config.storage_root.join(relative)).unwrap(),
                    *bytes
                );
            }
            let repeated = cursor
                .reconcile_checkpointed(cx, pool, config, &stop)
                .unwrap();
            assert_eq!((repeated.suppressed_conflicts, repeated.deferred), (9, 0));
            assert_checkpoint_unchanged(&checkpoint_path, &changed_checkpoint, &changed_bytes);

            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                pool,
                101,
                CONFLICT_DEREGISTERED_AT,
            )))
            .unwrap();
            let repaired = cursor
                .reconcile_checkpointed(cx, pool, config, &stop)
                .unwrap();
            assert_eq!(
                (
                    repaired.repaired,
                    repaired.suppressed_conflicts,
                    repaired.deferred
                ),
                (1, 8, 0)
            );
            assert_eq!((repaired.conflict_len, repaired.retry_len), (8, 0));
            let repaired_saved: Value =
                serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
            let retained = repaired_saved["conflicts"].as_array().unwrap();
            assert_eq!(retained.len(), 8);
            assert!(retained.iter().all(|entry| entry["id"] != 101));
            assert_ne!(
                checkpoint_file_identity(&fs::File::open(&checkpoint_path).unwrap()),
                checkpoint_file_identity(&changed_checkpoint)
            );
            let profile = assert_profile_committed(config);
            assert_eq!(profile["program"], "checkpoint-latest-program");
            assert_eq!(
                profile["deregistered_at"],
                timestamp(CONFLICT_DEREGISTERED_AT).unwrap()
            );
            assert_eq!(profile["contact_policy"], "block_all");
            assert_eq!(
                profile["extension"],
                json!({"evidence": "retain archived deregistration"})
            );

            // Retained conflicts must not occupy repair slots or prevent a
            // newly registered, later identity from reaching the archive.
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(110, 101, 'GreenStone', 'test', 'test', 'healthy late arrival', 1000000, 2000000)").unwrap();
            drop(conn);
            let later = cursor
                .reconcile_checkpointed(cx, pool, config, &stop)
                .unwrap();
            assert_eq!(
                (later.suppressed_conflicts, later.repaired, later.deferred),
                (8, 1, 0)
            );
            assert_eq!((later.conflict_len, later.retry_len), (8, 0));
            let later_saved: Value =
                serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
            assert_eq!(later_saved["after"], 110);
            assert_eq!(later_saved["conflicts"].as_array().unwrap().len(), 8);
            assert!(
                config
                    .storage_root
                    .join("projects/project/agents/GreenStone/profile.json")
                    .is_file()
            );
        });
    }

    #[test]
    fn conflict_survives_heartbeat_and_unrelated_head_without_publication_admission() {
        with_mailbox(|cx, pool, config, _| {
            install_deregistration_conflict(cx, pool, config);
            let bytes = fs::read(profile_path(config)).unwrap();
            let mut cursor = AgentReconcileCursor::default();
            let epoch = crate::archive_mutation_epoch();
            assert_single_conflict_round(cx, pool, config, &mut cursor, true);
            assert_eq!(crate::archive_mutation_epoch(), epoch);

            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE agents SET last_active_ts = 999999999 WHERE id = 101")
                .unwrap();
            drop(conn);
            fs::write(
                config.storage_root.join("unrelated.txt"),
                b"unrelated archive work",
            )
            .unwrap();
            crate::commit_paths_with_retry(
                &config.storage_root,
                config,
                "fixture: unrelated HEAD advance",
                &["unrelated.txt"],
            )
            .unwrap();
            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().target();
            during_native_mutation(config, || {
                assert_single_conflict_round(cx, pool, config, &mut cursor, false);
            });
            assert_eq!(fs::read(profile_path(config)).unwrap(), bytes);
            assert_eq!(repo.head().unwrap().target(), head);
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    #[test]
    fn changed_live_authority_rechecks_conflict_and_matching_ledger_repairs() {
        with_mailbox(|cx, pool, config, _| {
            let conflict = install_deregistration_conflict(cx, pool, config);
            let mut cursor = AgentReconcileCursor::default();
            assert_single_conflict_round(cx, pool, config, &mut cursor, true);
            assert_single_conflict_round(cx, pool, config, &mut cursor, false);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE agents SET program = 'new-program', model = 'new-model', reaper_exempt = 1 WHERE id = 101").unwrap();
            drop(conn);
            assert_single_conflict_round(cx, pool, config, &mut cursor, true);
            assert_single_conflict_round(cx, pool, config, &mut cursor, false);
            assert_eq!(assert_profile_committed(config), conflict);

            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                pool,
                101,
                CONFLICT_DEREGISTERED_AT,
            )))
            .unwrap();
            let latest = read_source(cx, pool, 101).unwrap();
            let repaired =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!(
                (
                    repaired.repaired,
                    repaired.deferred,
                    repaired.suppressed_conflicts
                ),
                (1, 0, 0)
            );
            assert_eq!((repaired.retry_len, repaired.conflict_len), (0, 0));
            let archived = assert_profile_committed(config);
            for (field, value) in latest.profile.as_object().unwrap() {
                assert_eq!(&archived[field], value, "fresh authority for {field}");
            }
            assert_eq!(archived["extension"], conflict["extension"]);
            assert_eq!(read_source(cx, pool, 101).unwrap(), latest);
            let complete =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!(
                (
                    complete.unchanged,
                    complete.suppressed_conflicts,
                    complete.conflict_len
                ),
                (1, 0, 0)
            );
        });
    }

    #[test]
    fn changed_working_and_committed_profile_and_project_evidence_is_rechecked() {
        with_mailbox(|cx, pool, config, _| {
            install_deregistration_conflict(cx, pool, config);
            let mut cursor = AgentReconcileCursor::default();
            assert_single_conflict_round(cx, pool, config, &mut cursor, true);
            assert_single_conflict_round(cx, pool, config, &mut cursor, false);
            for relative in [
                "projects/project/agents/BlueLake/profile.json",
                "projects/project/project.json",
            ] {
                for committed_only in [false, true] {
                    let path = config.storage_root.join(relative);
                    let working = fs::read(&path).unwrap();
                    let mut changed: Value = serde_json::from_slice(&working).unwrap();
                    changed["new_evidence"] = json!({"committed_only": committed_only});
                    crate::write_json(&path, &changed, true).unwrap();
                    if committed_only {
                        crate::commit_paths_with_retry(
                            &config.storage_root,
                            config,
                            "fixture: independently changed committed authority",
                            &[relative],
                        )
                        .unwrap();
                        fs::write(&path, &working).unwrap();
                    }
                    let expected_working = fs::read(&path).unwrap();
                    let repo = Repository::open(&config.storage_root).unwrap();
                    let head = repo.head().unwrap().target();
                    assert_single_conflict_round(cx, pool, config, &mut cursor, true);
                    assert_single_conflict_round(cx, pool, config, &mut cursor, false);
                    assert_eq!(fs::read(&path).unwrap(), expected_working);
                    assert_eq!(repo.head().unwrap().target(), head);
                }
            }
        });
    }

    #[test]
    fn cached_conflict_source_panic_retains_transient_debt_without_starving_repairs() {
        with_mailbox(|cx, pool, config, _| {
            let conflict = install_deregistration_conflict(cx, pool, config);
            let mut cursor = AgentReconcileCursor::default();
            assert_single_conflict_round(cx, pool, config, &mut cursor, true);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(102, 101, 'GreenStone', 'test', 'test', 'unaffected healthy profile', 1000000, 2000000)").unwrap();
            drop(conn);
            SOURCE_READ_PANIC.with(|slot| slot.set(Some((101, false, 1))));
            let report =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!(
                (report.deferred, report.deferred_transient, report.retry_len),
                (1, 1, 1)
            );
            assert_eq!(
                (
                    report.repaired,
                    report.suppressed_conflicts,
                    report.conflict_len
                ),
                (1, 0, 0)
            );
            assert_eq!(assert_profile_committed(config), conflict);
            assert!(
                config
                    .storage_root
                    .join("projects/project/agents/GreenStone/profile.json")
                    .is_file()
            );
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            assert_eq!(
                conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                0,
                "the transiently failed reader must have been retired"
            );
            drop(conn);
            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                cx,
                pool,
                101,
                CONFLICT_DEREGISTERED_AT,
            )))
            .unwrap();
            let resumed =
                reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!(
                (resumed.repaired, resumed.deferred, resumed.retry_len),
                (1, 0, 0)
            );
            assert_eq!((resumed.suppressed_conflicts, resumed.conflict_len), (0, 0));
            let archived = assert_profile_committed(config);
            assert_eq!(
                archived["deregistered_at"],
                timestamp(CONFLICT_DEREGISTERED_AT).unwrap()
            );
            assert_eq!(archived["contact_policy"], "block_all");
            assert_eq!(archived["extension"], conflict["extension"]);
        });
    }

    #[test]
    fn unreadable_evidence_and_invalid_source_are_not_hidden_by_cached_conflicts() {
        with_mailbox(|cx, pool, config, _| {
            install_deregistration_conflict(cx, pool, config);
            let bytes = fs::read(profile_path(config)).unwrap();
            let mut cursor = AgentReconcileCursor::default();
            assert_single_conflict_round(cx, pool, config, &mut cursor, true);
            fs::write(profile_path(config), b"{broken profile").unwrap();
            for _ in 0..2 {
                let report =
                    reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                        .unwrap();
                assert_eq!(
                    (
                        report.deferred,
                        report.suppressed_conflicts,
                        report.conflict_len
                    ),
                    (1, 0, 0)
                );
                assert_eq!(fs::read(profile_path(config)).unwrap(), b"{broken profile");
            }
            fs::write(profile_path(config), &bytes).unwrap();
            assert_single_conflict_round(cx, pool, config, &mut cursor, true);
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE agents SET reaper_exempt = 2 WHERE id = 101")
                .unwrap();
            drop(conn);
            for _ in 0..2 {
                let report =
                    reconcile_agent_batch(cx, pool, config, &mut cursor, &AtomicBool::new(false))
                        .unwrap();
                assert_eq!(
                    (
                        report.deferred,
                        report.suppressed_conflicts,
                        report.conflict_len
                    ),
                    (1, 0, 0)
                );
                assert_eq!((report.deferred_transient, report.retry_len), (0, 0));
                assert_eq!(fs::read(profile_path(config)).unwrap(), bytes);
            }
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            conn.execute_raw("UPDATE agents SET reaper_exempt = 0 WHERE id = 101")
                .unwrap();
            drop(conn);
            assert_single_conflict_round(cx, pool, config, &mut cursor, true);
            assert_single_conflict_round(cx, pool, config, &mut cursor, false);
        });
    }

    #[test]
    fn conflict_only_pages_advance_roster_without_requesting_catch_up() {
        with_mailbox(|cx, pool, config, _| {
            assert_eq!(reconcile(cx, pool, config).repaired, 1);
            crate::flush_async_commits();
            let project_path = config.storage_root.join("projects/project/project.json");
            let mut project: Value =
                serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
            project["human_key"] = json!("/foreign-project");
            crate::write_json(&project_path, &project, true).unwrap();
            let evidence = fs::read(&project_path).unwrap();
            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().target();
            let conn = outcome(block_on(pool.acquire(cx))).unwrap();
            for id in 102_i64..=133 {
                conn.execute_sync(
                    "INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(?, 101, ?, 'test', 'test', 'coordination', 1000000, 2000000)",
                    &[id.into(), format!("Agent{id}").into()],
                )
                .unwrap();
            }
            drop(conn);

            let mut cursor = AgentReconcileCursor::default();
            let stop = AtomicBool::new(false);
            // The second round's full page is the scheduling regression:
            // zero new deferrals and a remaining ceiling must not manufacture
            // productive catch-up work when every visit is suppressed.
            for (scanned, deferred, suppressed, retained, after, ceiling) in [
                (32, 32, 0, 32, 132, Some(133)),
                (1, 1, 0, 33, 133, None),
                (32, 0, 32, 33, 132, Some(133)),
                (1, 0, 1, 33, 133, None),
            ] {
                let report = reconcile_agent_batch(cx, pool, config, &mut cursor, &stop).unwrap();
                assert_eq!(report.scanned, scanned);
                assert_eq!(report.deferred, deferred);
                assert_eq!(report.suppressed_conflicts, suppressed);
                assert_eq!(report.conflict_len, retained);
                assert_eq!((cursor.after, cursor.ceiling), (after, ceiling));
                assert_eq!(
                    (report.repaired, report.unchanged, report.deferred_transient),
                    (0, 0, 0)
                );
                assert_eq!((report.retry_len, report.conflict_evicted), (0, 0));
                assert!(!report.budget_exhausted);
            }
            assert_eq!(fs::read(&project_path).unwrap(), evidence);
            assert_eq!(repo.head().unwrap().target(), head);
        });
    }

    const CONFLICT_PROCESS_PHASE: &str = "AM_TEST_AGENT_CONFLICT_CHECKPOINT_PHASE";
    const CONFLICT_PROCESS_ROOT: &str = "AM_TEST_AGENT_CONFLICT_CHECKPOINT_ROOT";
    const CONFLICT_PROCESS_READY: &str = "conflict-checkpoint-ready";

    fn conflict_checkpoint_process(scratch: &Path, seed: bool) {
        mcp_agent_mail_core::config::with_isolated_default_storage_root_for_test(|_| {
            let config = Config {
                database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                    &scratch.join("mail.sqlite3"),
                ),
                storage_root: scratch.join("archive"),
                ..Default::default()
            };
            if seed {
                fs::create_dir(&config.storage_root).unwrap();
            }
            let pool = DbPool::new(&mcp_agent_mail_db::DbPoolConfig {
                database_url: config.database_url.clone(),
                storage_root: Some(config.storage_root.clone()),
                min_connections: 1,
                max_connections: 1,
                warmup_connections: 0,
                // The second process opens the existing admitted mailbox;
                // this is a checkpoint/engine restart, not a daemon launch.
                run_migrations: seed,
                ..Default::default()
            })
            .unwrap();
            let cx = Cx::for_testing();
            let stop = AtomicBool::new(false);
            if seed {
                let conn = outcome(block_on(pool.acquire(&cx))).unwrap();
                conn.execute_raw("INSERT INTO projects(id, slug, human_key, created_at) VALUES(101, 'project', '/project', 1)").unwrap();
                conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts, registration_token) VALUES(101, 101, 'BlueLake', 'test', 'test', 'coordination', 1000000, 2000000, 'never-archive-this-secret')").unwrap();
                drop(conn);
                install_deregistration_conflict(&cx, &pool, &config);
                let mut cursor = AgentReconcileCursor::default();
                let first = cursor
                    .reconcile_checkpointed(&cx, &pool, &config, &stop)
                    .unwrap();
                assert_eq!(
                    (first.deferred, first.conflict_len, first.retry_len),
                    (1, 1, 0)
                );
                let saved: Value =
                    serde_json::from_slice(&fs::read(conflict_checkpoint_path(scratch)).unwrap())
                        .unwrap();
                assert_eq!(saved["conflicts"].as_array().unwrap().len(), 1);
                fs::write(
                    scratch.join(CONFLICT_PROCESS_READY),
                    b"durable checkpoint ready",
                )
                .unwrap();
                // Keep the actual cursor, pool and checkpoint lock alive for
                // the parent's forced termination. Bound an orphan's lifetime
                // as well if the parent itself disappears unexpectedly.
                let deadline = Instant::now() + std::time::Duration::from_secs(120);
                while Instant::now() < deadline {
                    std::thread::park_timeout(std::time::Duration::from_millis(100));
                }
                drop(cursor);
                panic!("parent did not terminate the checkpoint owner");
            }

            let path = conflict_checkpoint_path(scratch);
            let original_checkpoint: Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let conflicting = assert_profile_committed(&config);
            let repo = Repository::open(&config.storage_root).unwrap();
            let head = repo.head().unwrap().target();
            assert!(read_source(&cx, &pool, 101).unwrap().profile["deregistered_at"].is_null());
            let mut restored = AgentReconcileCursor::default();
            let repeated = restored
                .reconcile_checkpointed(&cx, &pool, &config, &stop)
                .unwrap();
            assert_eq!(
                (
                    repeated.suppressed_conflicts,
                    repeated.deferred,
                    repeated.repaired
                ),
                (1, 0, 0)
            );
            assert_eq!((repeated.conflict_len, repeated.retry_len), (1, 0));
            assert_eq!(assert_profile_committed(&config), conflicting);
            assert_eq!(repo.head().unwrap().target(), head);
            // A fresh Store must establish its own successful synchronization
            // witness. Capture its checkpoint only after that first pass; the
            // restored conflict still must not emit another refusal or repair.
            let pinned = fs::File::open(&path).unwrap();
            let before = fs::read(&path).unwrap();
            let restored_checkpoint: Value = serde_json::from_slice(&before).unwrap();
            assert_eq!(
                restored_checkpoint["conflicts"],
                original_checkpoint["conflicts"]
            );
            assert_eq!(
                restored_checkpoint["binding"],
                original_checkpoint["binding"]
            );
            for _ in 0..3 {
                let settled = restored
                    .reconcile_checkpointed(&cx, &pool, &config, &stop)
                    .unwrap();
                assert_eq!(
                    (
                        settled.suppressed_conflicts,
                        settled.deferred,
                        settled.repaired
                    ),
                    (1, 0, 0)
                );
                assert_checkpoint_unchanged(&path, &pinned, &before);
            }

            outcome(block_on(mcp_agent_mail_db::queries::deregister_agent(
                &cx,
                &pool,
                101,
                CONFLICT_DEREGISTERED_AT,
            )))
            .unwrap();
            let repaired = restored
                .reconcile_checkpointed(&cx, &pool, &config, &stop)
                .unwrap();
            assert_eq!(
                (
                    repaired.repaired,
                    repaired.deferred,
                    repaired.suppressed_conflicts
                ),
                (1, 0, 0)
            );
            assert_eq!((repaired.conflict_len, repaired.retry_len), (0, 0));
            let repaired_bytes = fs::read(&path).unwrap();
            let saved: Value = serde_json::from_slice(&repaired_bytes).unwrap();
            assert!(saved["conflicts"].as_array().unwrap().is_empty());
            assert!(saved["retries"].as_array().unwrap().is_empty());
            let repaired_file = fs::File::open(&path).unwrap();
            assert_ne!(
                checkpoint_file_identity(&repaired_file),
                checkpoint_file_identity(&pinned)
            );
            let profile = assert_profile_committed(&config);
            assert_eq!(profile["deregistered_at"], conflicting["deregistered_at"]);
            assert_eq!(profile["contact_policy"], "block_all");
            assert_eq!(profile["extension"], conflicting["extension"]);
            let healthy = restored
                .reconcile_checkpointed(&cx, &pool, &config, &stop)
                .unwrap();
            assert_eq!(
                (healthy.unchanged, healthy.conflict_len, healthy.retry_len),
                (1, 0, 0)
            );
            assert_checkpoint_unchanged(&path, &repaired_file, &repaired_bytes);
        });
    }

    struct OwnedConflictCheckpointProcess {
        child: std::process::Child,
        log: fs::File,
    }

    impl OwnedConflictCheckpointProcess {
        fn spawn(name: &str, phase: &str, scratch: &Path) -> Self {
            let log = tempfile::tempfile().unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CONFLICT_PROCESS_PHASE, phase)
                .env(CONFLICT_PROCESS_ROOT, scratch)
                .stdout(log.try_clone().unwrap())
                .stderr(log.try_clone().unwrap())
                .spawn()
                .unwrap();
            Self { child, log }
        }

        fn output(&mut self) -> String {
            use std::io::{Seek as _, SeekFrom};
            self.log.seek(SeekFrom::Start(0)).unwrap();
            let mut output = String::new();
            self.log.read_to_string(&mut output).unwrap();
            output
        }

        fn terminate(&mut self) -> std::process::ExitStatus {
            let _ = self.child.kill();
            self.child.wait().unwrap()
        }

        fn wait_ready(&mut self, ready: &Path) {
            let deadline = Instant::now() + std::time::Duration::from_secs(90);
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    panic!(
                        "checkpoint owner exited before termination ({status}): {}",
                        self.output()
                    );
                }
                if ready.is_file() {
                    return;
                }
                if Instant::now() >= deadline {
                    self.terminate();
                    panic!("checkpoint owner readiness timed out: {}", self.output());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        fn wait_success(&mut self) {
            let deadline = Instant::now() + std::time::Duration::from_secs(90);
            let status = loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    self.terminate();
                    panic!(
                        "checkpoint restart verification timed out: {}",
                        self.output()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            let output = self.output();
            assert!(
                status.success() && output.contains("1 passed; 0 failed"),
                "checkpoint restart verification failed ({status}): {output}"
            );
        }
    }

    impl Drop for OwnedConflictCheckpointProcess {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        }
    }

    #[test]
    fn checkpointed_conflicts_survive_process_crash_and_fresh_process_repair() {
        if let Ok(phase) = std::env::var(CONFLICT_PROCESS_PHASE) {
            let scratch =
                std::path::PathBuf::from(std::env::var_os(CONFLICT_PROCESS_ROOT).unwrap());
            let seed = match phase.as_str() {
                "seed" => true,
                "verify" => false,
                _ => panic!("unexpected checkpoint child phase: {phase}"),
            };
            conflict_checkpoint_process(&scratch, seed);
            return;
        }

        // The parent only owns isolated files and children; real process-global
        // database admission and archive operations happen inside the children.
        let scratch = tempfile::tempdir().unwrap();
        let thread = std::thread::current();
        let name = thread.name().expect("named libtest thread");
        let mut owner = OwnedConflictCheckpointProcess::spawn(name, "seed", scratch.path());
        owner.wait_ready(&scratch.path().join(CONFLICT_PROCESS_READY));
        let path = conflict_checkpoint_path(scratch.path());
        let pinned = fs::File::open(&path).unwrap();
        let before = fs::read(&path).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.with_extension("json.lock"))
            .unwrap();
        let blocked = fs2::FileExt::try_lock_exclusive(&lock).unwrap_err();
        assert_eq!(
            blocked.raw_os_error(),
            fs2::lock_contended_error().raw_os_error()
        );
        drop(lock);
        let terminated = owner.terminate();
        assert!(
            !terminated.success(),
            "the checkpoint owner must be killed abruptly"
        );
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(terminated.signal(), Some(nix::libc::SIGKILL));
        }
        assert_checkpoint_unchanged(&path, &pinned, &before);

        let mut restarted = OwnedConflictCheckpointProcess::spawn(name, "verify", scratch.path());
        restarted.wait_success();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(saved["conflicts"].as_array().unwrap().is_empty());
        assert!(saved["retries"].as_array().unwrap().is_empty());
    }
}
