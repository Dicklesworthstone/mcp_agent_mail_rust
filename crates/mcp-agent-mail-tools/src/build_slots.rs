//! Build slot cluster tools (coarse concurrency control)
//!
//! Ported from legacy Python:
//! - Only meaningful when `WORKTREES_ENABLED=1`
//! - Stores per-slot leases as JSON files under the per-project archive root:
//!   `{storage_root}/projects/{project_slug}/build_slots/{slot}/{agent_hash}.json`
//! - Conflicts are detected by scanning active (non-expired) leases.
//! - A per-slot filesystem lock serializes scan/resolve/write transactions.
//!   Contention is retryable; unreadable lease state never means an empty slot.
//! - Lease publication uses the locked directory's retained handles, private
//!   staging files, and durable replacement before returning a receipt.
//! - Retired/deregistered identities cannot acquire or renew a lease. An
//!   authorized inactive holder may still release its existing lease.
//! - Renew/release update the files actually inspected, including all owned
//!   active aliases left by older branch-keyed leases. Filenames are not owners.

use fastmcp::prelude::*;
use mcp_agent_mail_core::Config;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

#[cfg(test)]
use crate::tool_util::get_db_pool;
use crate::tool_util::{
    db_outcome_to_mcp_result, get_db_pool_for_request, legacy_tool_error, resolve_project,
};

// Leases are small control records, like archived profiles and reservations.
// Bound every reader and writer alike so a successful write remains readable.
const MAX_BUILD_SLOT_LEASE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildSlotLease {
    pub slot: String,
    pub agent: String,
    pub branch: Option<String>,
    pub exclusive: bool,
    pub acquired_ts: String,
    pub expires_ts: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub released_ts: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcquireBuildSlotResponse {
    pub granted: BuildSlotLease,
    pub conflicts: Vec<BuildSlotLease>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenewBuildSlotResponse {
    pub renewed: bool,
    pub expires_ts: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseBuildSlotResponse {
    pub released: bool,
    pub released_at: String,
}

fn safe_component(value: &str) -> String {
    let safe = value
        .trim()
        .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|', ' '], "_");
    // Prevent path traversal via special components.
    if safe.is_empty() || safe == "." || safe == ".." {
        "unknown".to_string()
    } else {
        safe
    }
}

fn project_archive_root(config: &Config, project_slug: &str) -> PathBuf {
    config.storage_root.join("projects").join(project_slug)
}

fn slot_dir(project_root: &Path, slot: &str) -> PathBuf {
    project_root.join("build_slots").join(safe_component(slot))
}

fn holder_identity(agent_name: &str, branch: Option<&str>) -> String {
    branch.map_or_else(|| agent_name.to_string(), |b| format!("{agent_name}:::{b}"))
}

fn lease_path_for_holder(slot_path: &Path, agent_name: &str, _branch: Option<&str>) -> PathBuf {
    // The lease file is keyed by agent alone so the same agent reuses a
    // single file across branch changes (see the one-agent-one-lease
    // invariant enforced by `existing_agent_lease_path` and
    // `collect_slot_conflicts`). The sha256 prefix keeps the on-disk name
    // stable even when `safe_component` sanitizes the agent name.
    let digest = Sha256::digest(agent_name.as_bytes());
    let short_hash = &hex::encode(digest)[..16];
    let holder_id = format!("{}--{short_hash}", safe_component(agent_name));
    slot_path.join(format!("{holder_id}.json"))
}

fn lease_matches_holder(lease: &BuildSlotLease, agent_name: &str, _branch: Option<&str>) -> bool {
    // Branches can change after acquisition. Older branch-keyed files can
    // also coexist, so renew/release must handle every matching stored lease
    // rather than infer ownership or the current path from a branch name.
    lease.agent == agent_name
}

fn legacy_lease_path_for_holder(
    slot_path: &Path,
    agent_name: &str,
    branch: Option<&str>,
) -> PathBuf {
    let holder_id = safe_component(&holder_identity(agent_name, branch));
    slot_path.join(format!("{holder_id}.json"))
}

fn existing_agent_lease_path(
    slot_path: &Path,
    agent_name: &str,
    branch: Option<&str>,
) -> std::io::Result<Option<PathBuf>> {
    let mut same_agent_paths = Vec::new();
    let entries = match std::fs::read_dir(slot_path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let lease = read_lease_json(&path)?;
        if lease.agent != agent_name {
            continue;
        }
        if lease.branch.as_deref() == branch {
            return Ok(Some(path));
        }
        same_agent_paths.push(path);
    }
    Ok(if same_agent_paths.len() == 1 {
        same_agent_paths.pop()
    } else {
        None
    })
}

fn resolve_holder_lease_path(
    slot_path: &Path,
    agent_name: &str,
    branch: Option<&str>,
) -> std::io::Result<PathBuf> {
    let preferred = lease_path_for_holder(slot_path, agent_name, branch);
    if preferred.exists() {
        return Ok(preferred);
    }

    let legacy = legacy_lease_path_for_holder(slot_path, agent_name, branch);
    if legacy.exists() {
        return Ok(legacy);
    }

    if let Some(existing) = existing_agent_lease_path(slot_path, agent_name, branch)? {
        return Ok(existing);
    }

    Ok(preferred)
}

fn compute_branch(repo_path: &str) -> Option<String> {
    let repo = git2::Repository::discover(repo_path).ok()?;
    let head = repo.head().ok()?;
    head.shorthand().ok().map(str::to_string)
}

#[cfg(test)]
fn read_active_leases(
    slot_path: &Path,
    now: chrono::DateTime<chrono::Utc>,
) -> std::io::Result<Vec<BuildSlotLease>> {
    Ok(read_active_lease_entries(slot_path, now)?
        .into_iter()
        .map(|entry| entry.lease)
        .collect())
}

#[derive(Debug)]
struct ActiveSlotLease {
    path: PathBuf,
    lease: BuildSlotLease,
    expires_at: chrono::DateTime<chrono::Utc>,
}

/// Never wait on a FIFO or follow a lease symlink while holding the slot lock.
/// The shared opener verifies the opened handle, and the bounded read catches
/// both oversized metadata and growth during reading. Invalid evidence is an
/// error even when it might have described an expired or released lease.
fn read_lease_json(path: &Path) -> std::io::Result<BuildSlotLease> {
    let bytes = mcp_agent_mail_core::disk::read_regular_file_no_follow_bounded(
        path,
        MAX_BUILD_SLOT_LEASE_BYTES,
    )
    .map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("cannot read build slot lease {}: {error}", path.display()),
        )
    })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid build slot lease {}: {error}", path.display()),
        )
    })
}

/// Retain the exact path alongside the validated record. A second filename
/// resolution can choose a stale preferred file instead of this active lease,
/// or even a different holder's file. Callers keep the slot lock throughout.
fn read_active_lease_entries(
    slot_path: &Path,
    now: chrono::DateTime<chrono::Utc>,
) -> std::io::Result<Vec<ActiveSlotLease>> {
    let mut results = Vec::new();
    let entries = match std::fs::read_dir(slot_path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(results),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let lease = read_lease_json(&path)?;
        let exp = chrono::DateTime::parse_from_rfc3339(&lease.expires_ts).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid build slot expiry {}: {error}", path.display()),
            )
        })?;
        let expires_at = exp.with_timezone(&chrono::Utc);
        if expires_at <= now {
            // Lease expired. We do not delete the file here to prevent a TOCTOU race
            // where another agent just renewed it. The file will be overwritten on next acquire.
            continue;
        }
        results.push(ActiveSlotLease {
            path,
            lease,
            expires_at,
        });
    }
    results.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(results)
}

/// Keep the no-follow directory and lock authority together. Holding a flock
/// on a displaced inode does not serialize a peer that opens its replacement.
/// Validate before publication and before returning a successful receipt.
#[derive(Debug)]
struct BuildSlotLock {
    directory: mcp_agent_mail_core::journal_io::JournalDirectory,
    file: std::fs::File,
}

impl BuildSlotLock {
    fn validate(&self) -> std::io::Result<()> {
        self.directory.validate_file(".slot.lock", &self.file)
    }
}

/// Hold one stable lock inode throughout a slot's read/modify/write operation.
/// Neither a symlink nor a special file may stand in for the slot directory or
/// lock. Never unlink the lock: another process may hold an open handle to it.
/// File close releases the OS lock, including on errors and unwinding.
/// `None` means the slot directory is absent and no creation was requested.
fn try_lock_slot(slot_path: &Path, create: bool) -> std::io::Result<Option<BuildSlotLock>> {
    let parent = slot_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = slot_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "build slot directory must have a Unicode final component",
            )
        })?;
    let directory =
        match mcp_agent_mail_core::journal_io::JournalDirectory::open(parent, name, create) {
            Ok(directory) => directory,
            Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
    let file = directory.open_file(
        ".slot.lock",
        mcp_agent_mail_core::journal_io::JournalFileMode::Lock,
    )?;
    // Non-blocking: never park an async executor thread behind another process.
    fs2::FileExt::try_lock_exclusive(&file)?;
    let guard = BuildSlotLock { directory, file };
    guard.validate()?;
    Ok(Some(guard))
}

fn slot_io_error(error: std::io::Error) -> McpError {
    let contended = error.kind() == std::io::ErrorKind::WouldBlock
        || error
            .raw_os_error()
            .is_some_and(|code| Some(code) == fs2::lock_contended_error().raw_os_error());
    if contended {
        return legacy_tool_error(
            "BUILD_SLOT_BUSY",
            "Another build-slot operation is in progress. No lease was changed; retry this call.",
            true,
            serde_json::json!({ "retry_after_ms": 50 }),
        );
    }
    if error.kind() == std::io::ErrorKind::InvalidData {
        return legacy_tool_error(
            "BUILD_SLOT_STATE_INVALID",
            format!(
                "Cannot safely read build-slot state: {error}. Repair the affected lease file before retrying."
            ),
            false,
            serde_json::json!({ "operation": "read_build_slot_leases" }),
        );
    }
    McpError::internal_error(format!("build slot I/O failed: {error}"))
}

fn encode_lease_json(lease: &BuildSlotLease) -> std::io::Result<String> {
    let text =
        serde_json::to_string_pretty(lease).map_err(|e| std::io::Error::other(e.to_string()))?;
    if text.len() as u64 > MAX_BUILD_SLOT_LEASE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("build slot lease exceeds the {MAX_BUILD_SLOT_LEASE_BYTES}-byte limit"),
        ));
    }
    Ok(text)
}

fn write_lease_json(
    directory: &mcp_agent_mail_core::journal_io::JournalDirectory,
    path: &Path,
    lease: &BuildSlotLease,
) -> std::io::Result<()> {
    let text = encode_lease_json(lease)?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if std::path::absolute(parent)? != directory.directory_path() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "build slot lease does not belong to the locked directory",
        ));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "build slot lease must have a Unicode filename",
            )
        })?;

    // A preferred or legacy filename is not ownership evidence, including for
    // an expired or released lease. Read through the same retained directory
    // that owns the slot lock; never re-resolve the parent for publication.
    match directory.open_file(name, mcp_agent_mail_core::journal_io::JournalFileMode::Read) {
        Ok(file) => {
            let mut bytes = Vec::new();
            (&file)
                .take(MAX_BUILD_SLOT_LEASE_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_BUILD_SLOT_LEASE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "existing build slot lease exceeds the byte limit",
                ));
            }
            let existing: BuildSlotLease = serde_json::from_slice(&bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            directory.validate_file(name, &file)?;
            if !lease_matches_holder(&existing, &lease.agent, lease.branch.as_deref()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "build slot lease {} belongs to another holder",
                        path.display()
                    ),
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    // The private staging file is created exclusively, synced before rename,
    // and published through retained handles. Directory sync and authority
    // checks complete before returning a successful lease receipt. Failed
    // staging evidence is preserved by the shared journal primitive.
    directory.atomic_write(name, |file| file.write_all(text.as_bytes()))
}

fn compute_renewed_expiry(
    now: chrono::DateTime<chrono::Utc>,
    current_expires_ts: &str,
    extend_seconds: i64,
) -> String {
    let current_expiry = chrono::DateTime::parse_from_rfc3339(current_expires_ts)
        .map_or(now, |value| value.with_timezone(&chrono::Utc));
    (std::cmp::max(now, current_expiry) + chrono::Duration::seconds(extend_seconds)).to_rfc3339()
}

#[derive(Debug, Clone, Copy)]
enum SlotOperation {
    Acquire,
    Renew,
    Release,
}

fn enforce_slot_lifecycle(
    agent: &mcp_agent_mail_db::AgentRow,
    deregistered_at: Option<i64>,
    operation: SlotOperation,
) -> McpResult<()> {
    // Withdrawing existing work must remain possible after retirement. This
    // function does not grant actor authority; the session check runs first.
    if matches!(operation, SlotOperation::Release) {
        return Ok(());
    }
    let (code, state) = if deregistered_at.is_some()
        || mcp_agent_mail_db::models::task_description_uses_reserved_deregistered_prefix(
            &agent.task_description,
        ) {
        // Imported Python tombstones need not also carry retired_at.
        ("AGENT_DEREGISTERED", "deregistered")
    } else if agent.retired_at.is_some() {
        ("AGENT_RETIRED", "retired")
    } else {
        return Ok(());
    };
    let action = match operation {
        SlotOperation::Acquire => "acquire",
        SlotOperation::Renew => "renew",
        SlotOperation::Release => "release",
    };
    Err(legacy_tool_error(
        code,
        format!(
            "Agent '{}' is {state} and cannot {action} a build-slot lease. \
             Use an active identity for new work; existing leases may still be released.",
            agent.name,
        ),
        false,
        serde_json::json!({
            "agent": agent.name,
            "project_id": agent.project_id,
            "operation": action,
            "retired_at": agent.retired_at,
        }),
    ))
}

async fn resolve_authorized_agent_name(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::pool::DbPool,
    project_id: i64,
    agent_name: &str,
    operation: SlotOperation,
) -> McpResult<String> {
    let agent_name = mcp_agent_mail_core::models::normalize_agent_name(agent_name)
        .unwrap_or_else(|| agent_name.to_string());
    let mut agent = match mcp_agent_mail_db::queries::get_agent(
        ctx.cx(),
        pool,
        project_id,
        &agent_name,
    )
    .await
    {
        asupersync::Outcome::Ok(agent) => agent,
        asupersync::Outcome::Err(mcp_agent_mail_db::DbError::NotFound { .. }) => {
            // Trusted-local callers historically need not register before
            // taking a slot. An unknown name still cannot borrow the identity
            // of a session already bound in this project.
            mcp_agent_mail_db::AgentRow {
                project_id,
                name: agent_name,
                ..mcp_agent_mail_db::AgentRow::default()
            }
        }
        other => db_outcome_to_mcp_result(other)?,
    };
    crate::session_identity::authorize_actor(ctx, &agent, false, "manage build slots")?;
    let deregistered_at = if !matches!(operation, SlotOperation::Release)
        && let Some(agent_id) = agent.id
    {
        // Resolve the canonical identity as before, but never use its cached
        // lifecycle to admit new filesystem work. Another process can retire
        // it without invalidating this process's cache, and a permanent ledger
        // entry is authoritative even when the profile has no tombstone text.
        agent = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::get_agent_by_id_fresh(ctx.cx(), pool, agent_id).await,
        )?;
        db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::get_agent_deregistered_at(ctx.cx(), pool, agent_id).await,
        )?
    } else {
        // Cleanup stays available to authorized inactive and trusted-local
        // unregistered holders; it never admits new work.
        None
    };
    // The database reads can yield; keep session authority and cancellation
    // checks current for the refreshed identity before touching lease files.
    crate::session_identity::authorize_actor(ctx, &agent, false, "manage build slots")?;
    enforce_slot_lifecycle(&agent, deregistered_at, operation)?;
    Ok(agent.name)
}

fn collect_slot_conflicts(
    active: Vec<BuildSlotLease>,
    agent_name: &str,
    _branch: Option<&str>,
    request_exclusive: bool,
) -> Vec<BuildSlotLease> {
    let mut conflicts = Vec::new();
    for entry in active {
        if entry.released_ts.is_some() {
            continue;
        }
        // Renewing/reacquiring your own lease should not self-conflict.
        if entry.agent == agent_name {
            continue;
        }
        // Exclusive request conflicts with any active holder.
        // Shared request conflicts only with existing exclusive holders.
        if request_exclusive || entry.exclusive {
            conflicts.push(entry);
        }
    }
    conflicts
}

// All filesystem transactions below are synchronous and contain no await.
// Their lock remains live through conflict detection, path resolution and the
// atomic lease write. Advisory conflicts still return a granted lease, as before.
fn acquire_slot_lease(
    slot_path: &Path,
    slot: &str,
    agent_name: &str,
    branch: Option<String>,
    ttl: i64,
    is_exclusive: bool,
) -> std::io::Result<AcquireBuildSlotResponse> {
    let slot_lock = try_lock_slot(slot_path, true)?
        .ok_or_else(|| std::io::Error::other("build slot directory was not created"))?;
    let now = chrono::Utc::now();
    let active = read_active_lease_entries(slot_path, now)?;
    let conflicts = collect_slot_conflicts(
        active.iter().map(|entry| entry.lease.clone()).collect(),
        agent_name,
        branch.as_deref(),
        is_exclusive,
    );
    let lease_path = resolve_holder_lease_path(slot_path, agent_name, branch.as_deref())?;
    let granted = BuildSlotLease {
        slot: slot.to_string(),
        agent: agent_name.to_string(),
        branch,
        exclusive: is_exclusive,
        acquired_ts: now.to_rfc3339(),
        expires_ts: (now + chrono::Duration::seconds(ttl)).to_rfc3339(),
        released_ts: None,
    };
    slot_lock.validate()?;
    write_lease_json(&slot_lock.directory, &lease_path, &granted)?;
    // Branch-keyed versions could leave several files for one logical holder.
    // Reacquiring replaces that holder's mode and expiry, so an older exclusive
    // alias must not continue conflicting after a successful shared acquisition.
    // Publish the replacement first: an interrupted cleanup keeps conservative
    // coverage, returns an error, and a retry can finish the remaining aliases.
    for mut entry in active {
        if entry.path == lease_path
            || !lease_matches_holder(&entry.lease, agent_name, granted.branch.as_deref())
            || entry.lease.released_ts.is_some()
        {
            continue;
        }
        entry.lease.released_ts = Some(granted.acquired_ts.clone());
        slot_lock.validate()?;
        write_lease_json(&slot_lock.directory, &entry.path, &entry.lease)?;
    }
    slot_lock.validate()?;
    Ok(AcquireBuildSlotResponse { granted, conflicts })
}

fn renew_slot_lease(
    slot_path: &Path,
    agent_name: &str,
    branch: Option<&str>,
    extend: i64,
) -> std::io::Result<RenewBuildSlotResponse> {
    let missing = RenewBuildSlotResponse {
        renewed: false,
        expires_ts: String::new(),
    };
    let Some(slot_lock) = try_lock_slot(slot_path, false)? else {
        return Ok(missing);
    };
    let now = chrono::Utc::now();
    let owned: Vec<_> = read_active_lease_entries(slot_path, now)?
        .into_iter()
        .filter(|entry| {
            lease_matches_holder(&entry.lease, agent_name, branch)
                && entry.lease.released_ts.is_none()
        })
        .collect();
    let Some(latest) = owned.iter().map(|entry| entry.expires_at).max() else {
        slot_lock.validate()?;
        return Ok(missing);
    };
    // One response expiry must describe every active alias. Extend from the
    // latest existing expiry, never shorten a longer-lived owned lease.
    let new_exp = compute_renewed_expiry(now, &latest.to_rfc3339(), extend);
    for mut entry in owned {
        entry.lease.expires_ts.clone_from(&new_exp);
        slot_lock.validate()?;
        write_lease_json(&slot_lock.directory, &entry.path, &entry.lease)?;
    }
    slot_lock.validate()?;
    Ok(RenewBuildSlotResponse {
        renewed: true,
        expires_ts: new_exp,
    })
}

fn release_slot_lease(
    slot_path: &Path,
    agent_name: &str,
    branch: Option<&str>,
) -> std::io::Result<ReleaseBuildSlotResponse> {
    let missing = ReleaseBuildSlotResponse {
        released: false,
        released_at: String::new(),
    };
    let Some(slot_lock) = try_lock_slot(slot_path, false)? else {
        return Ok(missing);
    };
    let now = chrono::Utc::now();
    let active = read_active_lease_entries(slot_path, now)?;
    let released_now = now.to_rfc3339();
    let mut response = missing;
    for mut entry in active {
        if !lease_matches_holder(&entry.lease, agent_name, branch) {
            continue;
        }
        let released_at = if let Some(existing) = &entry.lease.released_ts {
            existing.clone()
        } else {
            entry.lease.released_ts = Some(released_now.clone());
            slot_lock.validate()?;
            write_lease_json(&slot_lock.directory, &entry.path, &entry.lease)?;
            released_now.clone()
        };
        // A previously released alias must not short-circuit a remaining
        // active one after an interrupted release. Only successful completion
        // of the whole inventory reports success; an I/O error can leave a
        // released prefix for the next retry, never an invented rollback.
        response.released = true;
        // Choose a deterministic recorded marker without rewriting old ones.
        // Repeating a completed release returns the same marker, not "now".
        if released_at > response.released_at {
            response.released_at = released_at;
        }
    }
    slot_lock.validate()?;
    Ok(response)
}

fn worktrees_required() -> McpError {
    legacy_tool_error(
        "FEATURE_DISABLED",
        "Build slots are disabled. Enable WORKTREES_ENABLED to use this tool.",
        true,
        serde_json::json!({ "feature": "worktrees", "env_var": "WORKTREES_ENABLED" }),
    )
}

/// Acquire a build slot (advisory), optionally exclusive. Returns conflicts when another holder is active.
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Acquire a build slot (advisory), optionally exclusive. Returns conflicts when another holder is active."
)]
pub async fn acquire_build_slot(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    slot: String,
    ttl_seconds: Option<i64>,
    exclusive: Option<bool>,
) -> McpResult<String> {
    let config = &Config::get();
    if !config.worktrees_enabled {
        return Err(worktrees_required());
    }

    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let agent_name =
        resolve_authorized_agent_name(ctx, &pool, project_id, &agent_name, SlotOperation::Acquire)
            .await?;
    let ttl = ttl_seconds.map_or(3600, |t| t.clamp(60, 31_536_000)); // 1 hour default
    let branch = compute_branch(&project.human_key);
    let project_root = project_archive_root(config, &project.slug);
    let slot_path = slot_dir(&project_root, &slot);
    let response = acquire_slot_lease(
        &slot_path,
        &slot,
        &agent_name,
        branch,
        ttl,
        exclusive.unwrap_or(true),
    )
    .map_err(slot_io_error)?;
    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

/// Extend expiry for an existing build slot lease. No-op if missing.
///
/// # Conformance
/// Python-parity.
#[tool(description = "Extend expiry for an existing build slot lease. No-op if missing.")]
pub async fn renew_build_slot(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    slot: String,
    extend_seconds: Option<i64>,
) -> McpResult<String> {
    let config = &Config::get();
    if !config.worktrees_enabled {
        return Err(worktrees_required());
    }

    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let agent_name =
        resolve_authorized_agent_name(ctx, &pool, project_id, &agent_name, SlotOperation::Renew)
            .await?;
    let extend = extend_seconds.map_or(1800, |t| t.clamp(60, 31_536_000)); // 30 minutes default
    let branch = compute_branch(&project.human_key);
    let project_root = project_archive_root(config, &project.slug);
    let slot_path = slot_dir(&project_root, &slot);
    let response = renew_slot_lease(&slot_path, &agent_name, branch.as_deref(), extend)
        .map_err(slot_io_error)?;
    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

/// Mark an active slot lease as released (non-destructive; keeps JSON with `released_ts`).
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Mark an active slot lease as released (non-destructive; keeps JSON with released_ts)."
)]
pub async fn release_build_slot(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    slot: String,
) -> McpResult<String> {
    let config = &Config::get();
    if !config.worktrees_enabled {
        return Err(worktrees_required());
    }

    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let agent_name =
        resolve_authorized_agent_name(ctx, &pool, project_id, &agent_name, SlotOperation::Release)
            .await?;
    let branch = compute_branch(&project.human_key);
    let project_root = project_archive_root(config, &project.slug);
    let slot_path = slot_dir(&project_root, &slot);
    let response =
        release_slot_lease(&slot_path, &agent_name, branch.as_deref()).map_err(slot_io_error)?;
    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixtures may need to seed leases before installing a deliberately invalid
    // slot lock. Exercise the production publisher with a real directory handle
    // while leaving lock ownership to each test's operation under examination.
    fn write_lease_json(path: &Path, lease: &BuildSlotLease) -> std::io::Result<()> {
        encode_lease_json(lease)?;
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = std::path::absolute(parent)?;
        let root = parent
            .parent()
            .ok_or_else(|| std::io::Error::other("missing slot parent"))?;
        let name = parent
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| std::io::Error::other("missing slot name"))?;
        let directory = mcp_agent_mail_core::journal_io::JournalDirectory::open(root, name, true)?;
        super::write_lease_json(&directory, path, lease)
    }

    // -----------------------------------------------------------------------
    // safe_component
    // -----------------------------------------------------------------------

    #[test]
    fn safe_component_simple() {
        assert_eq!(safe_component("myslot"), "myslot");
    }

    #[test]
    fn safe_component_replaces_slashes() {
        assert_eq!(safe_component("path/to/slot"), "path_to_slot");
    }

    #[test]
    fn safe_component_replaces_backslash() {
        assert_eq!(safe_component("path\\to\\slot"), "path_to_slot");
    }

    #[test]
    fn safe_component_replaces_colon() {
        assert_eq!(safe_component("C:slot"), "C_slot");
    }

    #[test]
    fn safe_component_replaces_spaces() {
        assert_eq!(safe_component("my slot"), "my_slot");
    }

    #[test]
    fn safe_component_replaces_angle_brackets() {
        assert_eq!(safe_component("<slot>"), "_slot_");
    }

    #[test]
    fn safe_component_replaces_pipe() {
        assert_eq!(safe_component("a|b"), "a_b");
    }

    #[test]
    fn safe_component_replaces_star_and_question() {
        assert_eq!(safe_component("glob*pattern?"), "glob_pattern_");
    }

    #[test]
    fn safe_component_replaces_double_quote() {
        assert_eq!(safe_component(r#"a"b"#), "a_b");
    }

    #[test]
    fn safe_component_trims_whitespace() {
        assert_eq!(safe_component("  hello  "), "hello");
    }

    #[test]
    fn safe_component_dot_is_rejected() {
        assert_eq!(safe_component("."), "unknown");
    }

    #[test]
    fn safe_component_dotdot_is_rejected() {
        assert_eq!(safe_component(".."), "unknown");
    }

    #[test]
    fn safe_component_empty_returns_unknown() {
        assert_eq!(safe_component(""), "unknown");
    }

    #[test]
    fn safe_component_only_whitespace_returns_unknown() {
        assert_eq!(safe_component("   "), "unknown");
    }

    #[test]
    fn safe_component_multiple_special_chars() {
        assert_eq!(safe_component("a/b\\c:d*e"), "a_b_c_d_e");
    }

    // -----------------------------------------------------------------------
    // project_archive_root
    // -----------------------------------------------------------------------

    #[test]
    fn project_archive_root_builds_path() {
        let config = Config {
            storage_root: PathBuf::from("/data/archives"),
            ..Config::default()
        };
        let root = project_archive_root(&config, "my-project");
        assert_eq!(root, PathBuf::from("/data/archives/projects/my-project"));
    }

    // -----------------------------------------------------------------------
    // slot_dir
    // -----------------------------------------------------------------------

    #[test]
    fn slot_dir_sanitizes_name() {
        let root = PathBuf::from("/archive/my-project");
        let dir = slot_dir(&root, "my slot/name");
        assert_eq!(
            dir,
            PathBuf::from("/archive/my-project/build_slots/my_slot_name")
        );
    }

    #[test]
    fn lease_path_for_holder_is_stable_for_the_same_agent() {
        let slot_path = PathBuf::from("/archive/my-project/build_slots/default");
        let slash_branch = lease_path_for_holder(&slot_path, "BlueLake", Some("feature/x"));
        let underscore_branch = lease_path_for_holder(&slot_path, "BlueLake", Some("feature_x"));
        assert_eq!(
            slash_branch, underscore_branch,
            "the same agent should reuse a single lease file across branch changes"
        );
        let file_name = slash_branch
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap();
        assert!(file_name.starts_with("BlueLake--"));
        assert!(
            Path::new(file_name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        );
    }

    #[test]
    fn resolve_holder_lease_path_prefers_existing_legacy_file() {
        let slot_dir = tempfile::tempdir().unwrap();
        let legacy_path =
            legacy_lease_path_for_holder(slot_dir.path(), "BlueLake", Some("feature/x"));
        std::fs::write(&legacy_path, "{}").unwrap();

        let resolved =
            resolve_holder_lease_path(slot_dir.path(), "BlueLake", Some("feature/x")).unwrap();
        assert_eq!(resolved, legacy_path);
    }

    #[test]
    fn resolve_holder_lease_path_reuses_existing_same_agent_file_after_branch_change() {
        let slot_dir = tempfile::tempdir().unwrap();
        let existing_path = slot_dir.path().join("BlueLake--current.json");
        let lease = make_lease("BlueLake", Some("main"), true);
        std::fs::write(&existing_path, serde_json::to_string(&lease).unwrap()).unwrap();

        let resolved =
            resolve_holder_lease_path(slot_dir.path(), "BlueLake", Some("feature/x")).unwrap();
        assert_eq!(resolved, existing_path);
    }

    #[test]
    fn lease_matches_holder_ignores_branch_changes_for_same_agent() {
        let lease = make_lease("BlueLake", Some("main"), true);
        assert!(lease_matches_holder(&lease, "BlueLake", Some("main")));
        assert!(lease_matches_holder(&lease, "BlueLake", Some("feature")));
    }

    #[test]
    fn compute_renewed_expiry_extends_from_existing_future_expiry() {
        let now = chrono::Utc::now();
        let existing_expiry = (now + chrono::Duration::minutes(30)).to_rfc3339();
        let renewed = compute_renewed_expiry(now, &existing_expiry, 600);
        let renewed_ts = chrono::DateTime::parse_from_rfc3339(&renewed)
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(
            renewed_ts >= now + chrono::Duration::minutes(40),
            "renewing an active lease must not shorten it"
        );
    }

    #[test]
    fn read_active_leases_rejects_invalid_expiration() {
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();

        let valid = BuildSlotLease {
            slot: "slot-a".to_string(),
            agent: "agent-valid".to_string(),
            branch: Some("main".to_string()),
            exclusive: true,
            acquired_ts: now.to_rfc3339(),
            expires_ts: (now + chrono::Duration::hours(1)).to_rfc3339(),
            released_ts: None,
        };
        std::fs::write(
            dir.path().join("valid.json"),
            serde_json::to_string(&valid).unwrap(),
        )
        .unwrap();

        let invalid = serde_json::json!({
            "slot": "slot-a",
            "agent": "agent-invalid",
            "branch": "main",
            "exclusive": true,
            "acquired_ts": now.to_rfc3339(),
            "expires_ts": "not-a-timestamp",
            "released_ts": null
        });
        std::fs::write(dir.path().join("invalid.json"), invalid.to_string()).unwrap();

        let error = read_active_leases(dir.path(), now).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("invalid.json"));
    }

    // -----------------------------------------------------------------------
    // worktrees_required error (br-3h13.4.5)
    // -----------------------------------------------------------------------

    #[test]
    fn worktrees_required_error_contains_feature_disabled() {
        let err = worktrees_required();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("FEATURE_DISABLED") || msg.contains("disabled"),
            "error should mention FEATURE_DISABLED: {msg}"
        );
    }

    #[test]
    fn worktrees_required_error_mentions_env_var() {
        let err = worktrees_required();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("WORKTREES_ENABLED"),
            "error should mention WORKTREES_ENABLED env var: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // BuildSlotLease serde (br-3h13.4.5)
    // -----------------------------------------------------------------------

    #[test]
    fn lease_round_trip_serde() {
        let now = chrono::Utc::now();
        let lease = BuildSlotLease {
            slot: "build-1".to_string(),
            agent: "GoldFox".to_string(),
            branch: Some("main".to_string()),
            exclusive: true,
            acquired_ts: now.to_rfc3339(),
            expires_ts: (now + chrono::Duration::hours(1)).to_rfc3339(),
            released_ts: None,
        };
        let json = serde_json::to_string(&lease).unwrap();
        let parsed: BuildSlotLease = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.slot, "build-1");
        assert_eq!(parsed.agent, "GoldFox");
        assert_eq!(parsed.branch, Some("main".to_string()));
        assert!(parsed.exclusive);
        assert!(parsed.released_ts.is_none());
    }

    #[test]
    fn lease_with_released_ts() {
        let now = chrono::Utc::now();
        let lease = BuildSlotLease {
            slot: "build-2".to_string(),
            agent: "SilverWolf".to_string(),
            branch: None,
            exclusive: false,
            acquired_ts: now.to_rfc3339(),
            expires_ts: now.to_rfc3339(),
            released_ts: Some(now.to_rfc3339()),
        };
        let json = serde_json::to_string(&lease).unwrap();
        let parsed: BuildSlotLease = serde_json::from_str(&json).unwrap();
        assert!(parsed.released_ts.is_some());
        assert!(!parsed.exclusive);
        assert!(parsed.branch.is_none());
    }

    // -----------------------------------------------------------------------
    // Response serde (br-3h13.4.5)
    // -----------------------------------------------------------------------

    #[test]
    fn acquire_response_serde() {
        let now = chrono::Utc::now();
        let granted = BuildSlotLease {
            slot: "slot-x".to_string(),
            agent: "AgentA".to_string(),
            branch: Some("feature".to_string()),
            exclusive: true,
            acquired_ts: now.to_rfc3339(),
            expires_ts: (now + chrono::Duration::hours(1)).to_rfc3339(),
            released_ts: None,
        };
        let conflict = BuildSlotLease {
            slot: "slot-x".to_string(),
            agent: "AgentB".to_string(),
            branch: Some("main".to_string()),
            exclusive: true,
            acquired_ts: now.to_rfc3339(),
            expires_ts: (now + chrono::Duration::hours(1)).to_rfc3339(),
            released_ts: None,
        };
        let response = AcquireBuildSlotResponse {
            granted,
            conflicts: vec![conflict],
        };
        let json = serde_json::to_string(&response).unwrap();
        let parsed: AcquireBuildSlotResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.granted.slot, "slot-x");
        assert_eq!(parsed.conflicts.len(), 1);
        assert_eq!(parsed.conflicts[0].agent, "AgentB");
    }

    #[test]
    fn renew_response_serde() {
        let response = RenewBuildSlotResponse {
            renewed: true,
            expires_ts: "2026-02-12T12:00:00Z".to_string(),
        };
        let json = serde_json::to_string(&response).unwrap();
        let parsed: RenewBuildSlotResponse = serde_json::from_str(&json).unwrap();
        assert!(parsed.renewed);
        assert!(parsed.expires_ts.contains("2026"));
    }

    #[test]
    fn release_response_serde() {
        let response = ReleaseBuildSlotResponse {
            released: true,
            released_at: "2026-02-12T13:00:00Z".to_string(),
        };
        let json = serde_json::to_string(&response).unwrap();
        let parsed: ReleaseBuildSlotResponse = serde_json::from_str(&json).unwrap();
        assert!(parsed.released);
        assert!(parsed.released_at.contains("2026"));
    }

    // -----------------------------------------------------------------------
    // read_active_leases edge cases (br-3h13.4.5)
    // -----------------------------------------------------------------------

    #[test]
    fn read_active_leases_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let leases = read_active_leases(dir.path(), now).unwrap();
        assert!(leases.is_empty());
    }

    #[test]
    fn read_active_leases_non_json_files_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();

        std::fs::write(dir.path().join("readme.txt"), "hello").unwrap();
        std::fs::write(dir.path().join("config.yaml"), "key: value").unwrap();

        let leases = read_active_leases(dir.path(), now).unwrap();
        assert!(leases.is_empty());
    }

    #[test]
    fn read_active_leases_expired_lease_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();

        let expired = BuildSlotLease {
            slot: "slot-expired".to_string(),
            agent: "agent-old".to_string(),
            branch: Some("main".to_string()),
            exclusive: true,
            acquired_ts: (now - chrono::Duration::hours(2)).to_rfc3339(),
            expires_ts: (now - chrono::Duration::hours(1)).to_rfc3339(), // expired
            released_ts: None,
        };
        std::fs::write(
            dir.path().join("expired.json"),
            serde_json::to_string(&expired).unwrap(),
        )
        .unwrap();

        let leases = read_active_leases(dir.path(), now).unwrap();
        assert!(leases.is_empty(), "expired lease should be excluded");
    }

    #[test]
    fn read_active_leases_malformed_json_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();

        std::fs::write(dir.path().join("malformed.json"), "{ not valid json }").unwrap();

        let error = read_active_leases(dir.path(), now).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("malformed.json"));
    }

    #[test]
    fn read_active_leases_nonexistent_directory() {
        let now = chrono::Utc::now();
        let nonexistent = std::path::Path::new("/nonexistent/path/that/does/not/exist");
        let leases = read_active_leases(nonexistent, now).unwrap();
        assert!(
            leases.is_empty(),
            "nonexistent directory should return empty vec"
        );
    }

    fn make_lease(agent: &str, branch: Option<&str>, exclusive: bool) -> BuildSlotLease {
        let now = chrono::Utc::now();
        BuildSlotLease {
            slot: "slot-a".to_string(),
            agent: agent.to_string(),
            branch: branch.map(str::to_string),
            exclusive,
            acquired_ts: now.to_rfc3339(),
            expires_ts: (now + chrono::Duration::minutes(30)).to_rfc3339(),
            released_ts: None,
        }
    }

    #[test]
    fn collect_slot_conflicts_exclusive_request_conflicts_with_shared_holder() {
        let active = vec![make_lease("BlueLake", Some("main"), false)];
        let branch = Some("feature".to_string());
        let conflicts = collect_slot_conflicts(active, "GreenPeak", branch.as_deref(), true);
        assert_eq!(
            conflicts.len(),
            1,
            "exclusive requests should conflict with active shared holders"
        );
    }

    #[test]
    fn collect_slot_conflicts_shared_request_conflicts_with_exclusive_holder() {
        let active = vec![make_lease("BlueLake", Some("main"), true)];
        let branch = Some("feature".to_string());
        let conflicts = collect_slot_conflicts(active, "GreenPeak", branch.as_deref(), false);
        assert_eq!(
            conflicts.len(),
            1,
            "shared requests should conflict with existing exclusive holders"
        );
    }

    #[test]
    fn collect_slot_conflicts_shared_request_ignores_shared_holder() {
        let active = vec![make_lease("BlueLake", Some("main"), false)];
        let branch = Some("feature".to_string());
        let conflicts = collect_slot_conflicts(active, "GreenPeak", branch.as_deref(), false);
        assert!(
            conflicts.is_empty(),
            "shared requests should not conflict with other shared holders"
        );
    }

    #[test]
    fn collect_slot_conflicts_ignores_same_agent_branch() {
        let active = vec![make_lease("BlueLake", Some("main"), true)];
        let branch = Some("main".to_string());
        let conflicts = collect_slot_conflicts(active, "BlueLake", branch.as_deref(), true);
        assert!(
            conflicts.is_empty(),
            "agent reacquiring the same branch lease should not self-conflict"
        );
    }

    #[test]
    fn collect_slot_conflicts_same_agent_different_branch_is_not_a_conflict() {
        let active = vec![make_lease("BlueLake", Some("main"), true)];
        let branch = Some("feature".to_string());
        let conflicts = collect_slot_conflicts(active, "BlueLake", branch.as_deref(), true);
        assert!(
            conflicts.is_empty(),
            "the same agent should not self-conflict after a branch change"
        );
    }

    // Real filesystem transactions used by the MCP tools, not mock leases.

    #[test]
    fn slot_lock_is_nonblocking_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let first = try_lock_slot(dir.path(), true).unwrap().unwrap();
        let error = try_lock_slot(dir.path(), true).unwrap_err();
        assert_eq!(
            error.raw_os_error(),
            fs2::lock_contended_error().raw_os_error()
        );
        drop(first);
        let second = try_lock_slot(dir.path(), true).unwrap().unwrap();
        assert!(dir.path().join(".slot.lock").is_file());
        drop(second);
        assert!(dir.path().join(".slot.lock").is_file());
    }

    #[test]
    fn different_slots_do_not_share_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let _first = try_lock_slot(&dir.path().join("first"), true).unwrap();
        let _second = try_lock_slot(&dir.path().join("second"), true).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_slot_locks_refuse_all_mutations_without_touching_foreign_authority() {
        use std::os::unix::fs::PermissionsExt as _;

        for hard_link in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let slot = dir.path().join("slot");
            let owned = lease_path_for_holder(&slot, "BlueLake", None);
            write_lease_json(&owned, &make_lease("BlueLake", None, true)).unwrap();
            let before = std::fs::read(&owned).unwrap();
            let target = dir.path().join("foreign-lock");
            std::fs::write(&target, b"foreign lock evidence").unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
            let linked = slot.join(".slot.lock");
            if hard_link {
                std::fs::hard_link(&target, &linked).unwrap();
            } else {
                std::os::unix::fs::symlink(&target, &linked).unwrap();
            }

            assert!(try_lock_slot(&slot, true).is_err());
            assert!(acquire_slot_lease(&slot, "slot-a", "GreenPeak", None, 3600, true).is_err());
            assert!(renew_slot_lease(&slot, "BlueLake", None, 600).is_err());
            assert!(release_slot_lease(&slot, "BlueLake", None).is_err());
            assert_eq!(std::fs::read(&owned).unwrap(), before);
            assert!(!lease_path_for_holder(&slot, "GreenPeak", None).exists());
            assert_eq!(std::fs::read(&target).unwrap(), b"foreign lock evidence");
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o640,
                "refusing an aliased lock must not chmod its foreign target"
            );
            if !hard_link {
                assert_eq!(std::fs::read_link(&linked).unwrap(), target);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn linked_slot_directory_refuses_all_mutations_without_entering_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("foreign-slot");
        acquire_slot_lease(&target, "slot-a", "BlueLake", None, 3600, true).unwrap();
        let owned = lease_path_for_holder(&target, "BlueLake", None);
        let before = std::fs::read(&owned).unwrap();
        let linked = dir.path().join("slot");
        std::os::unix::fs::symlink(&target, &linked).unwrap();

        assert!(acquire_slot_lease(&linked, "slot-a", "GreenPeak", None, 3600, true).is_err());
        assert!(renew_slot_lease(&linked, "BlueLake", None, 600).is_err());
        assert!(release_slot_lease(&linked, "BlueLake", None).is_err());
        assert_eq!(std::fs::read(&owned).unwrap(), before);
        assert!(!lease_path_for_holder(&target, "GreenPeak", None).exists());
        assert_eq!(std::fs::read_link(&linked).unwrap(), target);

        let dangling = dir.path().join("dangling-slot");
        let missing = dir.path().join("must-stay-absent");
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();
        assert!(acquire_slot_lease(&dangling, "slot-a", "GreenPeak", None, 3600, true).is_err());
        assert!(renew_slot_lease(&dangling, "BlueLake", None, 600).is_err());
        assert!(release_slot_lease(&dangling, "BlueLake", None).is_err());
        assert!(!missing.exists());
        assert_eq!(std::fs::read_link(&dangling).unwrap(), missing);
    }

    #[test]
    fn directory_slot_lock_refuses_all_mutations_without_changing_leases() {
        let dir = tempfile::tempdir().unwrap();
        let owned = lease_path_for_holder(dir.path(), "BlueLake", None);
        write_lease_json(&owned, &make_lease("BlueLake", None, true)).unwrap();
        let before = std::fs::read(&owned).unwrap();
        std::fs::create_dir(dir.path().join(".slot.lock")).unwrap();

        assert!(acquire_slot_lease(dir.path(), "slot-a", "GreenPeak", None, 3600, true).is_err());
        assert!(renew_slot_lease(dir.path(), "BlueLake", None, 600).is_err());
        assert!(release_slot_lease(dir.path(), "BlueLake", None).is_err());
        assert_eq!(std::fs::read(&owned).unwrap(), before);
        assert!(!lease_path_for_holder(dir.path(), "GreenPeak", None).exists());
        assert!(dir.path().join(".slot.lock").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn slot_lock_fifo_is_rejected_without_waiting_for_a_peer() {
        const CHILD_SLOT: &str = "MCP_AGENT_MAIL_SLOT_LOCK_FIFO_TEST_PATH";
        const TEST: &str =
            "build_slots::tests::slot_lock_fifo_is_rejected_without_waiting_for_a_peer";
        const WITNESS: &str = "build-slot-lock-fifo-refused";

        if let Some(path) = std::env::var_os(CHILD_SLOT) {
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(5));
                eprintln!("build-slot lock waited on a writerless FIFO");
                std::process::exit(3);
            });
            let slot = Path::new(&path);
            assert!(try_lock_slot(slot, false).is_err());
            assert!(acquire_slot_lease(slot, "slot-a", "GreenPeak", None, 3600, true).is_err());
            assert!(renew_slot_lease(slot, "BlueLake", None, 600).is_err());
            assert!(release_slot_lease(slot, "BlueLake", None).is_err());
            println!("{WITNESS}");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let owned = lease_path_for_holder(dir.path(), "BlueLake", None);
        write_lease_json(&owned, &make_lease("BlueLake", None, true)).unwrap();
        let before = std::fs::read(&owned).unwrap();
        let fifo = dir.path().join(".slot.lock");
        assert!(
            std::process::Command::new("mkfifo")
                .args(["-m", "600"])
                .arg(&fifo)
                .status()
                .expect("create real writerless lock FIFO")
                .success()
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD_SLOT, dir.path())
            .current_dir(dir.path())
            .output()
            .expect("run bounded build-slot lock child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success()
                && stdout.contains(WITNESS)
                && stdout.contains("test result: ok. 1 passed;"),
            "child must pass exactly one test: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read(&owned).unwrap(), before);
        assert!(!lease_path_for_holder(dir.path(), "GreenPeak", None).exists());
        use std::os::unix::fs::FileTypeExt as _;
        assert!(
            std::fs::symlink_metadata(&fifo)
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }

    #[cfg(unix)]
    #[test]
    fn slot_guard_detects_replaced_lock_and_directory_authority() {
        let dir = tempfile::tempdir().unwrap();
        let slot = dir.path().join("slot");
        let guard = try_lock_slot(&slot, true).unwrap().unwrap();
        guard.validate().unwrap();
        std::fs::rename(slot.join(".slot.lock"), dir.path().join("retained-lock")).unwrap();
        std::fs::write(slot.join(".slot.lock"), b"replacement").unwrap();
        assert!(guard.validate().is_err());
        let replacement = try_lock_slot(&slot, false).unwrap().unwrap();
        replacement.validate().unwrap();

        std::fs::rename(&slot, dir.path().join("retained-slot")).unwrap();
        let current = try_lock_slot(&slot, true).unwrap().unwrap();
        assert!(guard.validate().is_err());
        assert!(replacement.validate().is_err());
        current.validate().unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("retained-slot/.slot.lock")).unwrap(),
            b"replacement"
        );
    }

    #[test]
    fn missing_slot_renew_and_release_do_not_create_directories() {
        let dir = tempfile::tempdir().unwrap();
        let slot = dir.path().join("absent");
        assert!(
            !renew_slot_lease(&slot, "BlueLake", None, 600)
                .unwrap()
                .renewed
        );
        assert!(
            !release_slot_lease(&slot, "BlueLake", None)
                .unwrap()
                .released
        );
        assert!(!slot.exists());
    }

    #[test]
    fn busy_slot_rejects_all_mutations_without_changing_lease() {
        let dir = tempfile::tempdir().unwrap();
        acquire_slot_lease(dir.path(), "slot-a", "BlueLake", None, 3600, true).unwrap();
        let lease_path = lease_path_for_holder(dir.path(), "BlueLake", None);
        let before = std::fs::read(&lease_path).unwrap();
        let lock = try_lock_slot(dir.path(), false).unwrap().unwrap();

        assert!(acquire_slot_lease(dir.path(), "slot-a", "GreenPeak", None, 3600, true).is_err());
        assert!(renew_slot_lease(dir.path(), "BlueLake", None, 600).is_err());
        assert!(release_slot_lease(dir.path(), "BlueLake", None).is_err());
        assert_eq!(std::fs::read(&lease_path).unwrap(), before);
        assert!(!lease_path_for_holder(dir.path(), "GreenPeak", None).exists());

        drop(lock);
        assert!(
            renew_slot_lease(dir.path(), "BlueLake", None, 600)
                .unwrap()
                .renewed
        );
        assert!(
            release_slot_lease(dir.path(), "BlueLake", None)
                .unwrap()
                .released
        );
    }

    #[test]
    fn acquired_holder_is_visible_to_next_advisory_acquisition() {
        let dir = tempfile::tempdir().unwrap();
        let first = acquire_slot_lease(dir.path(), "slot-a", "BlueLake", None, 3600, true).unwrap();
        assert!(first.conflicts.is_empty());
        let second =
            acquire_slot_lease(dir.path(), "slot-a", "GreenPeak", None, 3600, true).unwrap();
        assert_eq!(second.conflicts.len(), 1);
        assert_eq!(second.conflicts[0].agent, "BlueLake");
        assert_eq!(second.granted.agent, "GreenPeak");
        assert_eq!(
            read_active_leases(dir.path(), chrono::Utc::now())
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn acquisition_preserves_foreign_owners_at_preferred_and_legacy_paths() {
        for legacy in [false, true] {
            for state in ["active", "expired", "released"] {
                let dir = tempfile::tempdir().unwrap();
                let occupied = if legacy {
                    legacy_lease_path_for_holder(dir.path(), "BlueLake", Some("main"))
                } else {
                    lease_path_for_holder(dir.path(), "BlueLake", Some("main"))
                };
                let mut incumbent = make_lease("GreenPeak", Some("main"), true);
                if state == "expired" {
                    incumbent.expires_ts =
                        (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
                } else if state == "released" {
                    incumbent.released_ts = Some(chrono::Utc::now().to_rfc3339());
                }
                let original = serde_json::to_vec(&incumbent).unwrap();
                std::fs::write(&occupied, &original).unwrap();

                let error = acquire_slot_lease(
                    dir.path(),
                    "slot-a",
                    "BlueLake",
                    Some("main".to_string()),
                    3600,
                    true,
                )
                .unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
                assert_eq!(std::fs::read(&occupied).unwrap(), original);
                assert_eq!(
                    std::fs::read_dir(dir.path())
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .filter(|path| {
                            path.extension().and_then(|ext| ext.to_str()) == Some("json")
                        })
                        .count(),
                    1,
                    "failed acquisition must not publish another lease"
                );
                let lock = try_lock_slot(dir.path(), false).unwrap().unwrap();
                drop(lock);

                // Ordinary acquisition still succeeds and sees the preserved
                // incumbent whenever it remains active and unreleased.
                let next =
                    acquire_slot_lease(dir.path(), "slot-a", "RedStone", None, 3600, true).unwrap();
                if state == "active" {
                    assert_eq!(next.conflicts.len(), 1);
                    assert_eq!(next.conflicts[0].agent, "GreenPeak");
                } else {
                    assert!(next.conflicts.is_empty());
                }
                assert_eq!(std::fs::read(&occupied).unwrap(), original);
            }
        }
    }

    #[test]
    fn acquisition_can_replace_its_own_released_lease_after_a_branch_change() {
        let dir = tempfile::tempdir().unwrap();
        acquire_slot_lease(
            dir.path(),
            "slot-a",
            "BlueLake",
            Some("main".to_string()),
            3600,
            true,
        )
        .unwrap();
        assert!(
            release_slot_lease(dir.path(), "BlueLake", None)
                .unwrap()
                .released
        );
        let result = acquire_slot_lease(
            dir.path(),
            "slot-a",
            "BlueLake",
            Some("feature".to_string()),
            7200,
            false,
        )
        .unwrap();
        assert!(result.conflicts.is_empty());
        let stored = stored_lease(&lease_path_for_holder(dir.path(), "BlueLake", None));
        assert_eq!(stored.agent, "BlueLake");
        assert_eq!(stored.branch.as_deref(), Some("feature"));
        assert_eq!(stored.expires_ts, result.granted.expires_ts);
        assert!(stored.released_ts.is_none());
        assert!(!stored.exclusive);
    }

    #[cfg(unix)]
    #[test]
    fn acquisition_preserves_a_linked_destination_and_its_foreign_target() {
        let dir = tempfile::tempdir().unwrap();
        let slot = dir.path().join("slot");
        std::fs::create_dir(&slot).unwrap();
        let target = dir.path().join("foreign.json");
        let original = serde_json::to_vec(&make_lease("GreenPeak", None, true)).unwrap();
        std::fs::write(&target, &original).unwrap();
        let linked = lease_path_for_holder(&slot, "BlueLake", None);
        std::os::unix::fs::symlink(&target, &linked).unwrap();

        assert!(acquire_slot_lease(&slot, "slot-a", "BlueLake", None, 3600, true).is_err());
        assert_eq!(std::fs::read_link(&linked).unwrap(), target);
        assert_eq!(std::fs::read(&target).unwrap(), original);
        let _lock = try_lock_slot(&slot, false).unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn build_slot_publications_are_private_and_preserve_hardlinked_evidence() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = tempfile::tempdir().unwrap();
        let slot = dir.path().join("slot");
        let owned = lease_path_for_holder(&slot, "BlueLake", None);
        for operation in ["acquire", "renew", "release"] {
            match operation {
                "acquire" => {
                    acquire_slot_lease(&slot, "slot-a", "BlueLake", None, 3600, true).unwrap();
                }
                "renew" => {
                    assert!(
                        renew_slot_lease(&slot, "BlueLake", None, 600)
                            .unwrap()
                            .renewed
                    );
                }
                "release" => {
                    assert!(
                        release_slot_lease(&slot, "BlueLake", None)
                            .unwrap()
                            .released
                    );
                }
                _ => unreachable!(),
            }
            let metadata = std::fs::metadata(&owned).unwrap();
            assert_eq!(metadata.mode() & 0o777, 0o600, "{operation}");
            assert_eq!(metadata.nlink(), 1, "{operation}");
            assert_eq!(read_lease_json(&owned).unwrap().agent, "BlueLake");
            assert_eq!(std::fs::read_dir(&slot).unwrap().count(), 2, "{operation}");
        }

        let retained = dir.path().join("retained-lease.json");
        std::fs::hard_link(&owned, &retained).unwrap();
        let before = std::fs::read(&owned).unwrap();
        let inode = std::fs::metadata(&owned).unwrap().ino();
        assert!(acquire_slot_lease(&slot, "slot-a", "BlueLake", None, 3600, true).is_err());
        assert_eq!(std::fs::read(&owned).unwrap(), before);
        assert_eq!(std::fs::read(&retained).unwrap(), before);
        let metadata = std::fs::metadata(&owned).unwrap();
        assert_eq!(metadata.ino(), inode);
        assert_eq!(metadata.nlink(), 2);
        assert_eq!(std::fs::read_dir(&slot).unwrap().count(), 2);
    }

    #[test]
    fn lease_publication_refuses_a_path_outside_the_locked_slot() {
        let dir = tempfile::tempdir().unwrap();
        let locked_slot = dir.path().join("locked");
        let peer_slot = dir.path().join("peer");
        let lock = try_lock_slot(&locked_slot, true).unwrap().unwrap();
        acquire_slot_lease(&peer_slot, "slot-a", "BlueLake", None, 3600, true).unwrap();
        let peer = lease_path_for_holder(&peer_slot, "BlueLake", None);
        let before = std::fs::read(&peer).unwrap();
        let error =
            super::write_lease_json(&lock.directory, &peer, &make_lease("BlueLake", None, true))
                .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(&peer).unwrap(), before);
        assert_eq!(std::fs::read_dir(&locked_slot).unwrap().count(), 1);
        lock.validate().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn lease_publication_keeps_the_original_slot_authority_after_directory_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let slot = dir.path().join("slot");
        let displaced = dir.path().join("displaced");
        let peer_slot = dir.path().join("peer");
        acquire_slot_lease(&slot, "slot-a", "BlueLake", None, 3600, true).unwrap();
        acquire_slot_lease(&peer_slot, "slot-a", "BlueLake", None, 7200, false).unwrap();
        let owned = lease_path_for_holder(&slot, "BlueLake", None);
        let peer = lease_path_for_holder(&peer_slot, "BlueLake", None);
        let original = std::fs::read(&owned).unwrap();
        let peer_original = std::fs::read(&peer).unwrap();
        let lock = try_lock_slot(&slot, false).unwrap().unwrap();
        lock.validate().unwrap();
        std::fs::rename(&slot, &displaced).unwrap();
        std::os::unix::fs::symlink(&peer_slot, &slot).unwrap();

        assert!(
            super::write_lease_json(&lock.directory, &owned, &make_lease("BlueLake", None, true),)
                .is_err()
        );
        assert_eq!(std::fs::read_link(&slot).unwrap(), peer_slot);
        assert_eq!(std::fs::read(&peer).unwrap(), peer_original);
        assert_eq!(
            std::fs::read(lease_path_for_holder(&displaced, "BlueLake", None)).unwrap(),
            original
        );
        assert_eq!(std::fs::read_dir(&peer_slot).unwrap().count(), 2);
        assert_eq!(std::fs::read_dir(&displaced).unwrap().count(), 2);
    }

    #[test]
    fn renewal_after_release_does_not_resurrect_lease() {
        let dir = tempfile::tempdir().unwrap();
        acquire_slot_lease(
            dir.path(),
            "slot-a",
            "BlueLake",
            Some("main".to_string()),
            3600,
            true,
        )
        .unwrap();
        let released = release_slot_lease(dir.path(), "BlueLake", Some("feature")).unwrap();
        assert!(released.released);
        assert!(
            !renew_slot_lease(dir.path(), "BlueLake", Some("feature"), 600)
                .unwrap()
                .renewed
        );
        let repeated = release_slot_lease(dir.path(), "BlueLake", Some("feature")).unwrap();
        assert_eq!(repeated.released_at, released.released_at);
        let current: BuildSlotLease = serde_json::from_str(
            &std::fs::read_to_string(lease_path_for_holder(dir.path(), "BlueLake", None)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            current.released_ts.as_deref(),
            Some(released.released_at.as_str())
        );
    }

    #[test]
    fn invalid_slot_state_prevents_new_lease_and_releases_lock() {
        let dir = tempfile::tempdir().unwrap();
        let corrupt = dir.path().join("existing.json");
        std::fs::write(&corrupt, "{ incomplete").unwrap();
        let error =
            acquire_slot_lease(dir.path(), "slot-a", "BlueLake", None, 3600, true).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(!lease_path_for_holder(dir.path(), "BlueLake", None).exists());
        assert_eq!(std::fs::read_to_string(&corrupt).unwrap(), "{ incomplete");
        let _lock = try_lock_slot(dir.path(), false).unwrap().unwrap();
    }

    #[test]
    fn lease_reader_accepts_bounded_extensions_and_the_exact_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lease.json");
        let mut value =
            serde_json::to_value(make_lease("BlueLake", Some("fêature"), true)).unwrap();
        value["extension"] = serde_json::json!({"description": "保留"});
        let mut bytes = serde_json::to_vec(&value).unwrap();
        bytes.resize(usize::try_from(MAX_BUILD_SLOT_LEASE_BYTES).unwrap(), b' ');
        std::fs::write(&path, &bytes).unwrap();

        let lease = read_lease_json(&path).unwrap();
        assert_eq!(lease.agent, "BlueLake");
        assert_eq!(lease.branch.as_deref(), Some("fêature"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        bytes.push(b' ');
        std::fs::write(&path, &bytes).unwrap();
        let error = read_lease_json(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("lease.json"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn invalid_or_oversized_evidence_blocks_acquire_renew_release_and_resolution() {
        for invalid in ["json", "utf8", "expired-oversize", "released-oversize"] {
            let dir = tempfile::tempdir().unwrap();
            acquire_slot_lease(dir.path(), "slot-a", "BlueLake", None, 3600, true).unwrap();
            let owned = lease_path_for_holder(dir.path(), "BlueLake", None);
            let before = std::fs::read(&owned).unwrap();
            let obstacle = dir.path().join("unknown-lease.json");
            let bytes = match invalid {
                "json" => b"{ invalid".to_vec(),
                "utf8" => vec![0xff, 0xfe],
                _ => {
                    let mut value = serde_json::to_value(make_lease("RedFox", None, true)).unwrap();
                    if invalid == "expired-oversize" {
                        value["expires_ts"] = serde_json::json!("2020-01-01T00:00:00Z");
                    } else {
                        value["released_ts"] = serde_json::json!("2020-01-01T00:00:00Z");
                    }
                    value["extension"] = serde_json::json!(
                        "x".repeat(usize::try_from(MAX_BUILD_SLOT_LEASE_BYTES).unwrap())
                    );
                    serde_json::to_vec(&value).unwrap()
                }
            };
            std::fs::write(&obstacle, &bytes).unwrap();

            assert!(
                acquire_slot_lease(dir.path(), "slot-a", "GreenPeak", None, 3600, true).is_err()
            );
            assert!(renew_slot_lease(dir.path(), "BlueLake", None, 600).is_err());
            assert!(release_slot_lease(dir.path(), "BlueLake", None).is_err());
            assert!(resolve_holder_lease_path(dir.path(), "GreenPeak", None).is_err());
            assert!(write_lease_json(&obstacle, &make_lease("RedFox", None, true)).is_err());
            assert_eq!(std::fs::read(&owned).unwrap(), before, "case {invalid}");
            assert_eq!(std::fs::read(&obstacle).unwrap(), bytes, "case {invalid}");
            assert!(!lease_path_for_holder(dir.path(), "GreenPeak", None).exists());
            let _lock = try_lock_slot(dir.path(), false).unwrap().unwrap();
        }
    }

    #[test]
    fn oversized_publication_preserves_incumbent_and_does_not_stage_a_file() {
        let dir = tempfile::tempdir().unwrap();
        acquire_slot_lease(dir.path(), "slot-a", "BlueLake", None, 3600, true).unwrap();
        let _lock = try_lock_slot(dir.path(), false).unwrap().unwrap();
        let path = lease_path_for_holder(dir.path(), "BlueLake", None);
        let before = std::fs::read(&path).unwrap();
        let mut lease = read_lease_json(&path).unwrap();
        lease.branch = Some("x".repeat(usize::try_from(MAX_BUILD_SLOT_LEASE_BYTES).unwrap()));

        let error = write_lease_json(&path, &lease).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        let absent_parent = dir.path().join("not-created");
        assert!(write_lease_json(&absent_parent.join("lease.json"), &lease).is_err());
        assert!(!absent_parent.exists());
    }

    #[cfg(unix)]
    #[test]
    fn linked_lease_evidence_blocks_every_mutation_and_preserves_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let slot = dir.path().join("slot");
        acquire_slot_lease(&slot, "slot-a", "BlueLake", None, 3600, true).unwrap();
        let owned = lease_path_for_holder(&slot, "BlueLake", None);
        let before = std::fs::read(&owned).unwrap();
        let target = dir.path().join("foreign.json");
        let contents = serde_json::to_vec(&make_lease("RedFox", None, true)).unwrap();
        std::fs::write(&target, &contents).unwrap();
        let linked = slot.join("linked.json");
        std::os::unix::fs::symlink(&target, &linked).unwrap();

        assert!(acquire_slot_lease(&slot, "slot-a", "GreenPeak", None, 3600, true).is_err());
        assert!(renew_slot_lease(&slot, "BlueLake", None, 600).is_err());
        assert!(release_slot_lease(&slot, "BlueLake", None).is_err());
        assert!(resolve_holder_lease_path(&slot, "GreenPeak", None).is_err());
        assert!(write_lease_json(&linked, &make_lease("RedFox", None, true)).is_err());
        assert_eq!(std::fs::read_link(&linked).unwrap(), target);
        assert_eq!(std::fs::read(&target).unwrap(), contents);
        assert_eq!(std::fs::read(&owned).unwrap(), before);
        assert!(!lease_path_for_holder(&slot, "GreenPeak", None).exists());
        let _lock = try_lock_slot(&slot, false).unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn build_slot_operations_reject_fifo_without_waiting_for_a_writer() {
        const CHILD_PATH: &str = "MCP_AGENT_MAIL_SLOT_FIFO_TEST_PATH";
        const CHILD_OPERATION: &str = "MCP_AGENT_MAIL_SLOT_FIFO_TEST_OPERATION";
        const TEST: &str =
            "build_slots::tests::build_slot_operations_reject_fifo_without_waiting_for_a_writer";
        const WITNESS: &str = "build-slot-fifo-refused";

        if let Some(path) = std::env::var_os(CHILD_PATH) {
            // The regression used to block in open while holding the slot
            // flock. Bound only this private child, never the test runner.
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(5));
                eprintln!("build-slot operation waited on a writerless FIFO");
                std::process::exit(3);
            });
            let slot = Path::new(&path).parent().unwrap();
            let operation = std::env::var(CHILD_OPERATION).unwrap();
            let result = match operation.as_str() {
                "acquire" => {
                    acquire_slot_lease(slot, "slot-a", "GreenPeak", None, 3600, true).map(|_| ())
                }
                "renew" => renew_slot_lease(slot, "BlueLake", None, 600).map(|_| ()),
                "release" => release_slot_lease(slot, "BlueLake", None).map(|_| ()),
                "write" => write_lease_json(Path::new(&path), &make_lease("RedFox", None, true)),
                _ => panic!("unexpected FIFO test operation"),
            };
            assert!(result.is_err(), "writerless FIFO must be refused");
            let _lock = try_lock_slot(slot, false).unwrap().unwrap();
            println!("{WITNESS}");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        acquire_slot_lease(dir.path(), "slot-a", "BlueLake", None, 3600, true).unwrap();
        let owned = lease_path_for_holder(dir.path(), "BlueLake", None);
        let before = std::fs::read(&owned).unwrap();
        let fifo = dir.path().join("blocked.json");
        assert!(
            std::process::Command::new("mkfifo")
                .args(["-m", "600"])
                .arg(&fifo)
                .status()
                .expect("create real writerless FIFO")
                .success()
        );
        for operation in ["acquire", "renew", "release", "write"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD_PATH, &fifo)
                .env(CHILD_OPERATION, operation)
                .current_dir(dir.path())
                .output()
                .expect("run private bounded build-slot child");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success()
                    && stdout.contains(WITNESS)
                    && stdout.contains("test result: ok. 1 passed;"),
                "{operation} child must pass exactly one test: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(std::fs::read(&owned).unwrap(), before);
            assert!(!lease_path_for_holder(dir.path(), "GreenPeak", None).exists());
        }
        use std::os::unix::fs::FileTypeExt as _;
        assert!(
            std::fs::symlink_metadata(&fifo)
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }

    #[test]
    fn directory_read_failure_is_not_an_empty_slot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-a-directory");
        std::fs::write(&path, "occupied").unwrap();
        assert!(read_active_leases(&path, chrono::Utc::now()).is_err());
    }

    #[test]
    fn slot_errors_distinguish_retryable_contention_from_invalid_state() {
        let busy = slot_io_error(fs2::lock_contended_error());
        let data = busy.data.as_ref().unwrap();
        assert_eq!(data["error"]["type"], "BUILD_SLOT_BUSY");
        assert_eq!(data["error"]["recoverable"], true);

        let invalid = slot_io_error(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed lease",
        ));
        let data = invalid.data.as_ref().unwrap();
        assert_eq!(data["error"]["type"], "BUILD_SLOT_STATE_INVALID");
        assert_eq!(data["error"]["recoverable"], false);
    }

    #[test]
    fn lifecycle_admission_preserves_release_and_checks_imported_tombstones() {
        let mut agent = mcp_agent_mail_db::AgentRow {
            id: Some(81),
            project_id: 71,
            name: "BlueLake".into(),
            ..Default::default()
        };
        for operation in [
            SlotOperation::Acquire,
            SlotOperation::Renew,
            SlotOperation::Release,
        ] {
            enforce_slot_lifecycle(&agent, None, operation).unwrap();
        }
        agent.retired_at = Some(5_000_000);
        for operation in [SlotOperation::Acquire, SlotOperation::Renew] {
            let error = enforce_slot_lifecycle(&agent, None, operation).unwrap_err();
            assert_eq!(crate::tool_error_code(&error), Some("AGENT_RETIRED"));
        }
        enforce_slot_lifecycle(&agent, None, SlotOperation::Release).unwrap();
        for retired_at in [None, Some(5_000_000)] {
            agent.retired_at = retired_at;
            agent.task_description =
                "[DEREGISTERED at 2026-10-01 00:00:00] imported identity".into();
            for operation in [SlotOperation::Acquire, SlotOperation::Renew] {
                let error = enforce_slot_lifecycle(&agent, None, operation).unwrap_err();
                assert_eq!(crate::tool_error_code(&error), Some("AGENT_DEREGISTERED"));
            }
            enforce_slot_lifecycle(&agent, None, SlotOperation::Release).unwrap();
        }
    }

    fn stored_lease(path: &Path) -> BuildSlotLease {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn reacquisition_replaces_every_active_alias_with_one_current_holder() {
        for branch in ["one", "new-branch"] {
            let dir = tempfile::tempdir().unwrap();
            let first = legacy_lease_path_for_holder(dir.path(), "BlueLake", Some("one"));
            let second = legacy_lease_path_for_holder(dir.path(), "BlueLake", Some("two"));
            write_lease_json(&first, &make_lease("BlueLake", Some("one"), true)).unwrap();
            write_lease_json(&second, &make_lease("BlueLake", Some("two"), true)).unwrap();
            let expired_path = dir.path().join("expired.json");
            let mut expired = make_lease("BlueLake", Some("expired"), true);
            expired.expires_ts = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
            write_lease_json(&expired_path, &expired).unwrap();
            let released_path = dir.path().join("released.json");
            let mut released = make_lease("BlueLake", Some("released"), true);
            released.released_ts = Some("2000-01-01T00:00:00+00:00".into());
            write_lease_json(&released_path, &released).unwrap();
            let peer_path = dir.path().join("peer.json");
            write_lease_json(&peer_path, &make_lease("RedStone", None, false)).unwrap();
            let preserved: Vec<_> = [&expired_path, &released_path, &peer_path]
                .into_iter()
                .map(|path| (path, std::fs::read(path).unwrap()))
                .collect();

            let result = acquire_slot_lease(
                dir.path(),
                "slot-a",
                "BlueLake",
                Some(branch.into()),
                60,
                false,
            )
            .unwrap();

            assert!(result.conflicts.is_empty());
            let selected = if branch == "one" {
                first.clone()
            } else {
                lease_path_for_holder(dir.path(), "BlueLake", None)
            };
            let current = stored_lease(&selected);
            assert!(!current.exclusive);
            assert_eq!(current.branch.as_deref(), Some(branch));
            assert_eq!(current.expires_ts, result.granted.expires_ts);
            assert!(current.released_ts.is_none());
            for path in [&first, &second] {
                if path != &selected {
                    let alias = stored_lease(path);
                    assert!(alias.exclusive, "retain the superseded lease's history");
                    assert_eq!(alias.released_ts, Some(result.granted.acquired_ts.clone()));
                }
            }
            for (path, bytes) in preserved {
                assert_eq!(std::fs::read(path).unwrap(), bytes);
            }
            let next =
                acquire_slot_lease(dir.path(), "slot-a", "GreenPeak", None, 3600, false).unwrap();
            assert!(
                next.conflicts.is_empty(),
                "superseded exclusive aliases must not block a shared peer"
            );

            // The new lease remains authoritative if the same holder switches
            // back to exclusive; only one current conflict may be reported.
            acquire_slot_lease(
                dir.path(),
                "slot-a",
                "BlueLake",
                Some("another-branch".into()),
                3600,
                true,
            )
            .unwrap();
            let next =
                acquire_slot_lease(dir.path(), "slot-a", "GreenPeak", None, 3600, false).unwrap();
            assert_eq!(next.conflicts.len(), 1);
            assert_eq!(next.conflicts[0].agent, "BlueLake");
            assert_eq!(next.conflicts[0].branch.as_deref(), Some("another-branch"));
        }
    }

    #[test]
    fn reacquisition_preserves_aliases_when_inventory_or_destination_is_invalid() {
        for invalid in ["inventory", "destination"] {
            let dir = tempfile::tempdir().unwrap();
            let first = dir.path().join("one.json");
            let second = dir.path().join("two.json");
            write_lease_json(&first, &make_lease("BlueLake", Some("one"), true)).unwrap();
            write_lease_json(&second, &make_lease("BlueLake", Some("two"), true)).unwrap();
            let destination = lease_path_for_holder(dir.path(), "BlueLake", None);
            let obstacle = if invalid == "inventory" {
                let path = dir.path().join("invalid.json");
                std::fs::write(&path, "{ interrupted lease").unwrap();
                path
            } else {
                write_lease_json(&destination, &make_lease("GreenPeak", None, true)).unwrap();
                destination.clone()
            };
            let preserved: Vec<_> = [&first, &second, &obstacle]
                .into_iter()
                .map(|path| (path, std::fs::read(path).unwrap()))
                .collect();

            let error = acquire_slot_lease(
                dir.path(),
                "slot-a",
                "BlueLake",
                Some("new-branch".into()),
                3600,
                false,
            )
            .unwrap_err();

            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            for (path, bytes) in preserved {
                assert_eq!(std::fs::read(path).unwrap(), bytes, "case {invalid}");
            }
            if invalid == "inventory" {
                assert!(!destination.exists());
            }
            let _lock = try_lock_slot(dir.path(), false).unwrap().unwrap();
        }
    }

    #[test]
    fn renewal_updates_active_alias_not_expired_preferred_file() {
        let dir = tempfile::tempdir().unwrap();
        let preferred = lease_path_for_holder(dir.path(), "BlueLake", None);
        let alias = legacy_lease_path_for_holder(dir.path(), "BlueLake", Some("old-branch"));
        let mut expired = make_lease("BlueLake", Some("main"), true);
        expired.expires_ts = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        write_lease_json(&preferred, &expired).unwrap();
        let untouched = std::fs::read(&preferred).unwrap();
        let active = make_lease("BlueLake", Some("old-branch"), true);
        let expected = compute_renewed_expiry(chrono::Utc::now(), &active.expires_ts, 600);
        write_lease_json(&alias, &active).unwrap();

        let result = renew_slot_lease(dir.path(), "BlueLake", Some("new-branch"), 600).unwrap();

        assert!(result.renewed);
        assert_eq!(result.expires_ts, expected);
        assert_eq!(stored_lease(&alias).expires_ts, expected);
        assert_eq!(stored_lease(&alias).branch, active.branch);
        assert_eq!(std::fs::read(&preferred).unwrap(), untouched);
    }

    #[test]
    fn release_updates_active_alias_and_removes_its_advisory_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let preferred = lease_path_for_holder(dir.path(), "BlueLake", None);
        let alias = legacy_lease_path_for_holder(dir.path(), "BlueLake", Some("old-branch"));
        let mut expired = make_lease("BlueLake", None, true);
        expired.expires_ts = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        write_lease_json(&preferred, &expired).unwrap();
        let untouched = std::fs::read(&preferred).unwrap();
        write_lease_json(&alias, &make_lease("BlueLake", Some("old-branch"), true)).unwrap();

        let result = release_slot_lease(dir.path(), "BlueLake", Some("new-branch")).unwrap();

        assert!(result.released);
        assert_eq!(stored_lease(&alias).released_ts, Some(result.released_at));
        assert_eq!(std::fs::read(&preferred).unwrap(), untouched);
        let next = acquire_slot_lease(dir.path(), "slot-a", "GreenPeak", None, 3600, true).unwrap();
        assert!(
            next.conflicts.is_empty(),
            "released legacy lease still blocks another holder"
        );
    }

    #[test]
    fn release_settles_every_owned_alias_and_preserves_other_holders() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("branch-one.json");
        let second = dir.path().join("branch-two.json");
        let peer = dir.path().join("peer.json");
        write_lease_json(&first, &make_lease("BlueLake", Some("one"), true)).unwrap();
        write_lease_json(&second, &make_lease("BlueLake", Some("two"), false)).unwrap();
        write_lease_json(&peer, &make_lease("GreenPeak", None, true)).unwrap();
        let peer_before = std::fs::read(&peer).unwrap();

        let result = release_slot_lease(dir.path(), "BlueLake", Some("three")).unwrap();

        assert!(result.released);
        for path in [&first, &second] {
            assert_eq!(
                stored_lease(path).released_ts.as_deref(),
                Some(result.released_at.as_str())
            );
        }
        assert_eq!(std::fs::read(&peer).unwrap(), peer_before);
        let first_after = std::fs::read(&first).unwrap();
        let second_after = std::fs::read(&second).unwrap();
        let replay = release_slot_lease(dir.path(), "BlueLake", None).unwrap();
        assert_eq!(replay.released_at, result.released_at);
        assert_eq!(std::fs::read(&first).unwrap(), first_after);
        assert_eq!(std::fs::read(&second).unwrap(), second_after);
        assert!(!lease_path_for_holder(dir.path(), "BlueLake", None).exists());
    }

    #[test]
    fn renewal_extends_all_active_aliases_to_one_nonshortening_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("one.json");
        let second = dir.path().join("two.json");
        let released_path = dir.path().join("released.json");
        let peer = dir.path().join("peer.json");
        let short = make_lease("BlueLake", Some("one"), true);
        let mut long = make_lease("BlueLake", Some("two"), false);
        long.expires_ts = (chrono::Utc::now() + chrono::Duration::hours(4)).to_rfc3339();
        let mut released = make_lease("BlueLake", None, true);
        released.released_ts = Some(chrono::Utc::now().to_rfc3339());
        let expected = compute_renewed_expiry(chrono::Utc::now(), &long.expires_ts, 600);
        for (path, lease) in [
            (&first, &short),
            (&second, &long),
            (&released_path, &released),
        ] {
            write_lease_json(path, lease).unwrap();
        }
        write_lease_json(&peer, &make_lease("GreenPeak", None, true)).unwrap();
        let released_before = std::fs::read(&released_path).unwrap();
        let peer_before = std::fs::read(&peer).unwrap();

        let result = renew_slot_lease(dir.path(), "BlueLake", Some("changed"), 600).unwrap();

        assert!(result.renewed);
        assert_eq!(result.expires_ts, expected);
        assert_eq!(stored_lease(&first).expires_ts, expected);
        assert_eq!(stored_lease(&second).expires_ts, expected);
        assert_eq!(stored_lease(&first).branch, short.branch);
        assert_eq!(stored_lease(&second).branch, long.branch);
        assert_eq!(std::fs::read(&released_path).unwrap(), released_before);
        assert_eq!(std::fs::read(&peer).unwrap(), peer_before);
    }

    #[test]
    fn release_resumes_after_an_already_released_alias_without_short_circuiting() {
        let dir = tempfile::tempdir().unwrap();
        let completed = dir.path().join("a-completed.json");
        let pending = dir.path().join("z-pending.json");
        let mut old = make_lease("BlueLake", Some("one"), true);
        old.released_ts = Some("2000-01-01T00:00:00+00:00".into());
        write_lease_json(&completed, &old).unwrap();
        write_lease_json(&pending, &make_lease("BlueLake", Some("two"), true)).unwrap();
        let completed_before = std::fs::read(&completed).unwrap();

        let result = release_slot_lease(dir.path(), "BlueLake", None).unwrap();

        assert!(result.released);
        assert_eq!(
            stored_lease(&pending).released_ts.as_deref(),
            Some(result.released_at.as_str())
        );
        assert_eq!(std::fs::read(&completed).unwrap(), completed_before);
        assert_eq!(
            release_slot_lease(dir.path(), "BlueLake", None)
                .unwrap()
                .released_at,
            result.released_at,
        );
        assert!(
            !renew_slot_lease(dir.path(), "BlueLake", None, 600)
                .unwrap()
                .renewed
        );
    }

    #[test]
    fn existing_filename_never_redirects_renewal_or_release_into_another_holder() {
        for release in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let foreign = lease_path_for_holder(dir.path(), "BlueLake", None);
            let owned = dir.path().join("actual-owned-lease.json");
            write_lease_json(&foreign, &make_lease("GreenPeak", None, true)).unwrap();
            write_lease_json(&owned, &make_lease("BlueLake", Some("old"), true)).unwrap();
            let foreign_before = std::fs::read(&foreign).unwrap();
            let owned_before = std::fs::read(&owned).unwrap();
            if release {
                assert!(
                    release_slot_lease(dir.path(), "BlueLake", None)
                        .unwrap()
                        .released
                );
                assert!(stored_lease(&owned).released_ts.is_some());
            } else {
                assert!(
                    renew_slot_lease(dir.path(), "BlueLake", None, 600)
                        .unwrap()
                        .renewed
                );
            }
            assert_eq!(std::fs::read(&foreign).unwrap(), foreign_before);
            assert_ne!(std::fs::read(&owned).unwrap(), owned_before);
        }
    }

    #[test]
    fn alias_mutations_validate_the_complete_inventory_before_any_write() {
        for release in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let owned = dir.path().join("owned.json");
            write_lease_json(&owned, &make_lease("BlueLake", None, true)).unwrap();
            let original = std::fs::read(&owned).unwrap();
            let invalid = dir.path().join("invalid.json");
            std::fs::write(&invalid, "{ interrupted lease").unwrap();
            let error = if release {
                release_slot_lease(dir.path(), "BlueLake", None).unwrap_err()
            } else {
                renew_slot_lease(dir.path(), "BlueLake", None, 600).unwrap_err()
            };
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert_eq!(std::fs::read(&owned).unwrap(), original);
            assert_eq!(
                std::fs::read_to_string(&invalid).unwrap(),
                "{ interrupted lease"
            );
            let _lock = try_lock_slot(dir.path(), false).unwrap().unwrap();
        }
    }

    #[test]
    fn public_build_slot_calls_reach_the_inventoried_alias() {
        lifecycle_mailbox(|ctx, pool, config, key| {
            let root = project_archive_root(config, "slot-lifecycle");
            let slot = slot_dir(&root, "aliases");
            let preferred = lease_path_for_holder(&slot, "BlueLake", None);
            let alias = legacy_lease_path_for_holder(&slot, "BlueLake", Some("old"));
            let mut expired = make_lease("BlueLake", None, true);
            expired.expires_ts = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
            write_lease_json(&preferred, &expired).unwrap();
            write_lease_json(&alias, &make_lease("BlueLake", Some("old"), true)).unwrap();
            let preferred_before = std::fs::read(&preferred).unwrap();
            fastmcp_core::block_on(async {
                let agent = mcp_agent_mail_db::queries::get_agent_by_id_fresh(ctx.cx(), pool, 81)
                    .await
                    .into_result()
                    .unwrap();
                crate::session_identity::bind(ctx, &agent);
                let result = renew_build_slot(
                    ctx,
                    key.into(),
                    "BlueLake".into(),
                    "aliases".into(),
                    Some(600),
                )
                .await
                .unwrap();
                let result: RenewBuildSlotResponse = serde_json::from_str(&result).unwrap();
                assert!(result.renewed);
                assert_eq!(stored_lease(&alias).expires_ts, result.expires_ts);
                let result =
                    release_build_slot(ctx, key.into(), "BlueLake".into(), "aliases".into())
                        .await
                        .unwrap();
                let result: ReleaseBuildSlotResponse = serde_json::from_str(&result).unwrap();
                assert!(result.released);
                assert_eq!(stored_lease(&alias).released_ts, Some(result.released_at));
            });
            assert_eq!(std::fs::read(&preferred).unwrap(), preferred_before);
        });
    }

    fn lifecycle_mailbox(
        test: impl FnOnce(&McpContext, &mcp_agent_mail_db::DbPool, &Config, &str),
    ) {
        let temp = tempfile::tempdir().unwrap();
        let storage_root = temp.path().join("archive");
        let project = temp.path().join("project");
        std::fs::create_dir_all(&storage_root).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let database_url =
            mcp_agent_mail_core::disk::sqlite_url_from_path(&temp.path().join("mail.sqlite3"));
        let root = storage_root.to_string_lossy().into_owned();
        let key = project.to_string_lossy().into_owned();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", database_url.as_str()),
                ("STORAGE_ROOT", root.as_str()),
                ("WORKTREES_ENABLED", "true"),
                ("MESSAGING_SESSION_IDENTITY", "true"),
            ],
            || {
                Config::reset_cached();
                let config = Config::get();
                let pool = get_db_pool().unwrap();
                let ctx = McpContext::with_state(
                    asupersync::Cx::for_testing(),
                    1,
                    fastmcp_core::SessionState::new(),
                );
                let conn = fastmcp_core::block_on(pool.acquire(ctx.cx()))
                    .into_result()
                    .unwrap();
                let escaped_key = key.replace('\'', "''");
                conn.execute_raw(&format!(
                    "INSERT INTO projects(id, slug, human_key, created_at) VALUES(71, 'slot-lifecycle', '{escaped_key}', 1)"
                )).unwrap();
                conn.execute_raw("INSERT INTO agents(id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES(81, 71, 'BlueLake', 'test', 'test', 'active', 1, 1), (82, 71, 'RedStone', 'test', 'test', '[DEREGISTERED at 2026-10-01 00:00:00] imported identity', 1, 1)").unwrap();
                drop(conn);
                test(&ctx, &pool, &config, &key);
                drop(pool);
                Config::reset_cached();
            },
        );
    }

    #[test]
    fn public_slots_refuse_retired_work_preserve_release_and_resume_after_unretire() {
        lifecycle_mailbox(|ctx, pool, config, key| {
            fastmcp_core::block_on(async {
                let agent = mcp_agent_mail_db::queries::get_agent_by_id_fresh(ctx.cx(), pool, 81)
                    .await
                    .into_result()
                    .unwrap();
                crate::session_identity::bind(ctx, &agent);
                let acquired = acquire_build_slot(
                    ctx,
                    key.into(),
                    "BlueLake".into(),
                    "existing".into(),
                    Some(3600),
                    None,
                )
                .await
                .unwrap();
                let acquired: AcquireBuildSlotResponse = serde_json::from_str(&acquired).unwrap();
                assert_eq!(acquired.granted.agent, "BlueLake");
                let root = project_archive_root(config, "slot-lifecycle");
                let existing = slot_dir(&root, "existing");
                let path = lease_path_for_holder(&existing, "BlueLake", None);
                let before = std::fs::read(&path).unwrap();
                db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::set_agent_retired_at(
                        ctx.cx(),
                        pool,
                        81,
                        Some(mcp_agent_mail_db::now_micros()),
                    )
                    .await,
                )
                .unwrap();
                let acquire_error = acquire_build_slot(
                    ctx,
                    key.into(),
                    "BlueLake".into(),
                    "new-work".into(),
                    None,
                    None,
                )
                .await
                .unwrap_err();
                let renew_error =
                    renew_build_slot(ctx, key.into(), "BlueLake".into(), "existing".into(), None)
                        .await
                        .unwrap_err();
                assert_eq!(
                    crate::tool_error_code(&acquire_error),
                    Some("AGENT_RETIRED")
                );
                assert_eq!(crate::tool_error_code(&renew_error), Some("AGENT_RETIRED"));
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert!(!slot_dir(&root, "new-work").exists());
                let released =
                    release_build_slot(ctx, key.into(), "BlueLake".into(), "existing".into())
                        .await
                        .unwrap();
                assert!(
                    serde_json::from_str::<ReleaseBuildSlotResponse>(&released)
                        .unwrap()
                        .released
                );
                db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::set_agent_retired_at(ctx.cx(), pool, 81, None)
                        .await,
                )
                .unwrap();
                let reacquired = acquire_build_slot(
                    ctx,
                    key.into(),
                    "BlueLake".into(),
                    "existing".into(),
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(
                    serde_json::from_str::<AcquireBuildSlotResponse>(&reacquired)
                        .unwrap()
                        .granted
                        .released_ts
                        .is_none()
                );
                let renewed =
                    renew_build_slot(ctx, key.into(), "BlueLake".into(), "existing".into(), None)
                        .await
                        .unwrap();
                assert!(
                    serde_json::from_str::<RenewBuildSlotResponse>(&renewed)
                        .unwrap()
                        .renewed
                );
            });
        });
    }

    #[test]
    fn public_slots_recognize_imported_deregistration_without_retirement_timestamp() {
        lifecycle_mailbox(|ctx, pool, config, key| {
            let root = project_archive_root(config, "slot-lifecycle");
            let existing = slot_dir(&root, "imported");
            acquire_slot_lease(&existing, "imported", "RedStone", None, 3600, true).unwrap();
            let path = lease_path_for_holder(&existing, "RedStone", None);
            let before = std::fs::read(&path).unwrap();
            fastmcp_core::block_on(async {
                let acquire_error = acquire_build_slot(
                    ctx,
                    key.into(),
                    "RedStone".into(),
                    "new-work".into(),
                    None,
                    None,
                )
                .await
                .unwrap_err();
                let renew_error =
                    renew_build_slot(ctx, key.into(), "RedStone".into(), "imported".into(), None)
                        .await
                        .unwrap_err();
                assert_eq!(
                    crate::tool_error_code(&acquire_error),
                    Some("AGENT_DEREGISTERED")
                );
                assert_eq!(
                    crate::tool_error_code(&renew_error),
                    Some("AGENT_DEREGISTERED")
                );
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert!(!slot_dir(&root, "new-work").exists());
                let released =
                    release_build_slot(ctx, key.into(), "RedStone".into(), "imported".into())
                        .await
                        .unwrap();
                assert!(
                    serde_json::from_str::<ReleaseBuildSlotResponse>(&released)
                        .unwrap()
                        .released
                );
                let row = db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::get_agent(ctx.cx(), pool, 71, "RedStone").await,
                )
                .unwrap();
                assert!(row.retired_at.is_none());
                assert!(row.task_description.starts_with("[DEREGISTERED "));
            });
        });
    }

    #[test]
    fn public_slots_refuse_ledger_only_deregistration_and_preserve_release() {
        lifecycle_mailbox(|ctx, pool, config, key| {
            fastmcp_core::block_on(async {
                let agent = mcp_agent_mail_db::queries::get_agent_by_id_fresh(ctx.cx(), pool, 81)
                    .await
                    .into_result()
                    .unwrap();
                crate::session_identity::bind(ctx, &agent);
                acquire_build_slot(
                    ctx,
                    key.into(),
                    "BlueLake".into(),
                    "existing".into(),
                    Some(3600),
                    None,
                )
                .await
                .unwrap();
                let root = project_archive_root(config, "slot-lifecycle");
                let path = lease_path_for_holder(&slot_dir(&root, "existing"), "BlueLake", None);
                let before = std::fs::read(&path).unwrap();
                let external = mcp_agent_mail_db::DbConn::open_file(pool.sqlite_path()).unwrap();
                external
                    .execute_raw("INSERT INTO agent_deregistrations(agent_id, deregistered_at) VALUES(81, 123)")
                    .unwrap();
                drop(external);

                // A normal profile is not proof of active lifecycle state.
                let profile = db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::get_agent(ctx.cx(), pool, 71, "BlueLake").await,
                )
                .unwrap();
                assert!(profile.retired_at.is_none());
                assert_eq!(profile.task_description, "active");
                let acquire = acquire_build_slot(
                    ctx,
                    key.into(),
                    "BlueLake".into(),
                    "new-work".into(),
                    None,
                    None,
                )
                .await;
                let renew =
                    renew_build_slot(ctx, key.into(), "BlueLake".into(), "existing".into(), None)
                        .await;
                for result in [acquire, renew] {
                    assert_eq!(
                        result.as_ref().err().and_then(crate::tool_error_code),
                        Some("AGENT_DEREGISTERED")
                    );
                }
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert!(!slot_dir(&root, "new-work").exists());
                let released =
                    release_build_slot(ctx, key.into(), "BlueLake".into(), "existing".into())
                        .await
                        .unwrap();
                assert!(
                    serde_json::from_str::<ReleaseBuildSlotResponse>(&released)
                        .unwrap()
                        .released
                );
                assert!(stored_lease(&path).released_ts.is_some());
                assert_eq!(
                    db_outcome_to_mcp_result(
                        mcp_agent_mail_db::queries::get_agent_deregistered_at(ctx.cx(), pool, 81)
                            .await,
                    )
                    .unwrap(),
                    Some(123)
                );
            });
        });
    }

    #[test]
    fn public_slots_recheck_external_retirement_before_file_mutation() {
        lifecycle_mailbox(|ctx, pool, config, key| {
            fastmcp_core::block_on(async {
                acquire_build_slot(
                    ctx,
                    key.into(),
                    "BlueLake".into(),
                    "existing".into(),
                    Some(3600),
                    None,
                )
                .await
                .unwrap();
                let root = project_archive_root(config, "slot-lifecycle");
                let path = lease_path_for_holder(&slot_dir(&root, "existing"), "BlueLake", None);
                let before = std::fs::read(&path).unwrap();
                let external = mcp_agent_mail_db::DbConn::open_file(pool.sqlite_path()).unwrap();
                external
                    .execute_raw("UPDATE agents SET retired_at = 123 WHERE id = 81")
                    .unwrap();
                drop(external);
                let cached = db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::get_agent(ctx.cx(), pool, 71, "BlueLake").await,
                )
                .unwrap();
                assert!(
                    cached.retired_at.is_none(),
                    "fixture must retain stale cached authority"
                );
                let acquire = acquire_build_slot(
                    ctx,
                    key.into(),
                    "BlueLake".into(),
                    "new-work".into(),
                    None,
                    None,
                )
                .await;
                let renew =
                    renew_build_slot(ctx, key.into(), "BlueLake".into(), "existing".into(), None)
                        .await;
                for result in [acquire, renew] {
                    assert_eq!(
                        result.as_ref().err().and_then(crate::tool_error_code),
                        Some("AGENT_RETIRED")
                    );
                }
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert!(!slot_dir(&root, "new-work").exists());
                let released =
                    release_build_slot(ctx, key.into(), "BlueLake".into(), "existing".into())
                        .await
                        .unwrap();
                assert!(
                    serde_json::from_str::<ReleaseBuildSlotResponse>(&released)
                        .unwrap()
                        .released
                );
                assert!(stored_lease(&path).released_ts.is_some());
            });
        });
    }

    #[test]
    fn public_slots_observe_external_unretirement_despite_cached_retirement() {
        lifecycle_mailbox(|ctx, pool, _, key| {
            fastmcp_core::block_on(async {
                db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::set_agent_retired_at(ctx.cx(), pool, 81, Some(123))
                        .await,
                )
                .unwrap();
                let external = mcp_agent_mail_db::DbConn::open_file(pool.sqlite_path()).unwrap();
                external
                    .execute_raw("UPDATE agents SET retired_at = NULL WHERE id = 81")
                    .unwrap();
                drop(external);
                let cached = db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::get_agent(ctx.cx(), pool, 71, "BlueLake").await,
                )
                .unwrap();
                assert_eq!(cached.retired_at, Some(123));
                let acquired = acquire_build_slot(
                    ctx,
                    key.into(),
                    "BlueLake".into(),
                    "resumed".into(),
                    Some(3600),
                    None,
                )
                .await
                .unwrap();
                assert_eq!(
                    serde_json::from_str::<AcquireBuildSlotResponse>(&acquired)
                        .unwrap()
                        .granted
                        .agent,
                    "BlueLake"
                );
                let renewed =
                    renew_build_slot(ctx, key.into(), "BlueLake".into(), "resumed".into(), None)
                        .await
                        .unwrap();
                assert!(
                    serde_json::from_str::<RenewBuildSlotResponse>(&renewed)
                        .unwrap()
                        .renewed
                );
            });
        });
    }

    #[test]
    fn public_slot_release_does_not_bypass_session_authority_for_inactive_peers() {
        lifecycle_mailbox(|ctx, pool, config, key| {
            let root = project_archive_root(config, "slot-lifecycle");
            let existing = slot_dir(&root, "peer");
            acquire_slot_lease(&existing, "peer", "RedStone", None, 3600, true).unwrap();
            let path = lease_path_for_holder(&existing, "RedStone", None);
            let before = std::fs::read(&path).unwrap();
            fastmcp_core::block_on(async {
                let agent = mcp_agent_mail_db::queries::get_agent_by_id_fresh(ctx.cx(), pool, 81)
                    .await
                    .into_result()
                    .unwrap();
                crate::session_identity::bind(ctx, &agent);
                let acquire_error = acquire_build_slot(
                    ctx,
                    key.into(),
                    "RedStone".into(),
                    "new-work".into(),
                    None,
                    None,
                )
                .await
                .unwrap_err();
                let release_error =
                    release_build_slot(ctx, key.into(), "RedStone".into(), "peer".into())
                        .await
                        .unwrap_err();
                assert_eq!(
                    crate::tool_error_code(&acquire_error),
                    Some("SESSION_IDENTITY_MISMATCH")
                );
                assert_eq!(
                    crate::tool_error_code(&release_error),
                    Some("SESSION_IDENTITY_MISMATCH")
                );
            });
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(!slot_dir(&root, "new-work").exists());
        });
    }

    #[test]
    fn public_slots_preserve_trusted_local_unregistered_callers() {
        lifecycle_mailbox(|ctx, pool, _, key| {
            fastmcp_core::block_on(async {
                let acquired = acquire_build_slot(
                    ctx,
                    key.into(),
                    "GreenCastle".into(),
                    "unregistered".into(),
                    None,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(
                    serde_json::from_str::<AcquireBuildSlotResponse>(&acquired)
                        .unwrap()
                        .granted
                        .agent,
                    "GreenCastle"
                );
                let renewed = renew_build_slot(
                    ctx,
                    key.into(),
                    "GreenCastle".into(),
                    "unregistered".into(),
                    None,
                )
                .await
                .unwrap();
                assert!(
                    serde_json::from_str::<RenewBuildSlotResponse>(&renewed)
                        .unwrap()
                        .renewed
                );
                let released = release_build_slot(
                    ctx,
                    key.into(),
                    "GreenCastle".into(),
                    "unregistered".into(),
                )
                .await
                .unwrap();
                assert!(
                    serde_json::from_str::<ReleaseBuildSlotResponse>(&released)
                        .unwrap()
                        .released
                );
                assert!(matches!(
                    mcp_agent_mail_db::queries::get_agent(ctx.cx(), pool, 71, "GreenCastle").await,
                    asupersync::Outcome::Err(mcp_agent_mail_db::DbError::NotFound { .. }),
                ));
            });
        });
    }
}
