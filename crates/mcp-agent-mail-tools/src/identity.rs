//! Identity cluster tools
//!
//! Tools for project and agent identity management:
//! - `health_check`: Infrastructure status
//! - `ensure_project`: Create/ensure project exists
//! - `register_agent`: Register or update agent
//! - `create_agent_identity`: Create new agent identity
//! - whois: Agent profile lookup

use asupersync::Outcome;
use fastmcp::McpErrorCode;
use fastmcp::prelude::*;
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::{DbConn, micros_to_iso};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};

use crate::messaging::try_dispatch_archive_write;
#[cfg(test)]
use crate::tool_util::get_db_pool;
use crate::tool_util::{
    db_error_to_mcp_error, db_outcome_to_mcp_result, get_authoritative_live_db_pool,
    get_coalescer_bypass_read_db_pool, get_db_pool_for_request, get_read_db_pool,
    legacy_tool_error, resolve_existing_project, resolve_project,
};

/// Classify a [`mcp_agent_mail_db::DbError`] as retryable at the tool layer
/// for `register_agent` (#98). Matches the same shape the lib.rs error mapper
/// converts into a `RESOURCE_BUSY` MCP response — those are by definition
/// transient lock/contention signals that the server is already advertising
/// as "wait a moment and try again", so an extra server-side retry before
/// surfacing one to the client is unambiguously safe.
fn is_register_retryable(err: &mcp_agent_mail_db::DbError) -> bool {
    use mcp_agent_mail_db::DbError;
    match err {
        DbError::ResourceBusy(_) => true,
        DbError::Sqlite(msg) | DbError::Schema(msg) | DbError::Pool(msg) => {
            mcp_agent_mail_db::is_lock_error(msg)
        }
        _ => false,
    }
}

fn register_agent_retry_sleep_ms(attempt: u32, now_ns: u64) -> u64 {
    // 500ms / 1000ms / 1500ms / 2000ms ladder with truly symmetric ±20% jitter.
    // The jitter has to go in both directions — a one-sided saturating_sub
    // variant would only push the sleep later, which keeps same-tick retry
    // batches in lock-step on the early half of each interval. Mapping the
    // entropy into [0, 2*jitter] and re-centering at `jitter` gives full
    // ±jitter coverage; saturating_{add,sub} keeps us safe on degenerate
    // attempts near u64::MAX.
    let base_ms: u64 = 500u64.saturating_mul(u64::from(attempt).saturating_add(1));
    let jitter = (base_ms / 5).max(1);
    let span = jitter.saturating_mul(2).saturating_add(1);
    let entropy = now_ns % span;
    if entropy >= jitter {
        base_ms.saturating_add(entropy - jitter)
    } else {
        base_ms.saturating_sub(jitter - entropy)
    }
}

/// Persist a freshly-generated registration token for `agent_id` with a
/// tool-layer retry ladder.
///
/// #105 documented a caller-visible write failure where the single UPDATE
/// that stamps a new registration token raced with a transient degraded
/// storage window and immediately surfaced `RESOURCE_BUSY` to the MCP
/// client (which then had to retry the whole `register_agent` call, losing
/// the freshly-generated token on the first attempt). The inner DB layer
/// already has its own MVCC retry budget; this wrapper mirrors the coarse
/// 4-attempt / 500/1000/1500/2000 ms ladder that `register_agent` uses so
/// the burst settles inside the server process. Retry is gated on the
/// same lock/busy classifier — we never retry on a hard error.
async fn persist_agent_registration_token_with_retry(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    agent: &mcp_agent_mail_db::AgentRow,
    registration_token: &str,
) -> Outcome<(), mcp_agent_mail_db::DbError> {
    const UPDATE_TOKEN_TOOL_RETRIES: u32 = 4;
    let mut attempt: u32 = 0;
    loop {
        let out = mcp_agent_mail_db::queries::update_agent_registration_token_guarded(
            ctx.cx(),
            pool,
            agent,
            registration_token,
        )
        .await;

        let should_retry = matches!(&out, Outcome::Err(err) if is_register_retryable(err));
        if !should_retry || attempt >= UPDATE_TOKEN_TOOL_RETRIES {
            return out;
        }

        tracing::warn!(
            attempt,
            max = UPDATE_TOKEN_TOOL_RETRIES,
            agent = %agent.name,
            "update_agent_registration_token: tool-layer retry on RESOURCE_BUSY"
        );
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0u64, |d| u64::from(d.subsec_nanos()));
        let sleep_ms = register_agent_retry_sleep_ms(attempt, now_ns);
        // Thread sleep, NOT `asupersync::time::sleep` (GH#203 class): tools run
        // under fastmcp's nested-block_on sync bridge, where runtime timer
        // wheels are not pumped — an awaited timer sleep parks forever. The
        // backoff is short and bounded, so blocking the thread is correct.
        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
        attempt = attempt.saturating_add(1);
    }
}

/// Tool-layer retry wrapper for #98: `register_agent` is the entry tool
/// that every multi-agent swarm calls first, so it sees the tallest
/// concurrent burst of any tool. The inner `run_with_mvcc_retry` already
/// widens retries (16 attempts, ~29s budget), but a same-instant burst of
/// 6+ distinct-`project_key` callers can still exhaust the inner budget
/// because each write serialises on the WAL. Wrap one more coarse level
/// outside the DB call so the burst settles inside the server process
/// instead of surfacing a transient `RESOURCE_BUSY` to every integrator
/// (which would then have to reimplement its own per-tool retry policy).
#[allow(clippy::too_many_arguments)]
async fn register_agent_db_with_retry(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    agent_name: &str,
    program: &str,
    model: &str,
    task_description: Option<&str>,
    policy: &str,
    reaper_exempt: Option<bool>,
    expected_identity: Option<&mcp_agent_mail_db::AgentRow>,
) -> Outcome<mcp_agent_mail_db::AgentRow, mcp_agent_mail_db::DbError> {
    const REGISTER_AGENT_TOOL_RETRIES: u32 = 4;
    let mut attempt: u32 = 0;
    loop {
        let out = mcp_agent_mail_db::queries::register_agent_guarded(
            ctx.cx(),
            pool,
            project_id,
            agent_name,
            program,
            model,
            task_description,
            Some(policy),
            reaper_exempt,
            expected_identity,
        )
        .await;

        let should_retry = matches!(&out, Outcome::Err(err) if is_register_retryable(err));
        if !should_retry || attempt >= REGISTER_AGENT_TOOL_RETRIES {
            break out;
        }

        tracing::warn!(
            attempt,
            max = REGISTER_AGENT_TOOL_RETRIES,
            "register_agent: tool-layer retry on RESOURCE_BUSY"
        );
        // 500 / 1000 / 1500 / 2000 ms ladder, ±20% jitter from the low
        // bits of wall-clock so a same-tick boot batch does not
        // re-collide in lock-step on every retry.
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0u64, |d| u64::from(d.subsec_nanos()));
        let sleep_ms = register_agent_retry_sleep_ms(attempt, now_ns);
        // Thread sleep, NOT `asupersync::time::sleep` (GH#203 class):
        // tools run under fastmcp's nested-block_on sync bridge, where
        // runtime timer wheels are not pumped — an awaited timer sleep
        // parks forever. The backoff is short and bounded, so blocking
        // the thread is correct.
        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
        attempt = attempt.saturating_add(1);
    }
}

/// Maximum short adjective+noun draws before using the extended namespace.
///
/// Keep readable short names for lightly used projects, but bound the work
/// spent searching a finite vocabulary that includes retired identities.
pub const AUTO_NAME_SHORT_DRAWS: u32 = 4;

/// Maximum total candidate draws, including names with a 128-bit random suffix.
///
/// The extended namespace keeps allocation practical after every short name
/// has been used (GH#415). A total budget still bounds pathological collisions.
pub const AUTO_NAME_MAX_DRAWS: u32 = 16;

/// Claim a FRESH auto-generated agent name (GH#213).
///
/// A no-name `register_agent` call must never mutate an existing agent's
/// identity fields. The historical bug: the auto-generated name was fed into
/// the same `INSERT .. ON CONFLICT(project_id, name) DO UPDATE` upsert used
/// for explicit re-registration, so a random draw that collided with an
/// already-registered agent silently overwrote that agent's `program` and
/// `task_description` while acking the caller as a fresh registration.
///
/// This claims the name through [`mcp_agent_mail_db::queries::create_agent`]
/// (strict insert-if-absent inside a single immediate transaction, returning
/// `DbError::Duplicate` both when the pre-check sees the row and when a
/// concurrent writer wins the unique `(project_id, name)` constraint — a
/// SELECT-based/constraint-based detection, deliberately not `changes()`,
/// which reports 0 under FrankenSQLite). After [`AUTO_NAME_SHORT_DRAWS`] short
/// draws, it uses adjective+noun names with independent 128-bit random suffixes.
/// Both live and retired rows retain their names, credentials and history;
/// allocation never un-retires or adopts a collided identity. The whole search
/// remains bounded by [`AUTO_NAME_MAX_DRAWS`].
///
/// The registration proof gate is enforced per candidate name, before any row
/// is written, preserving the "proof is checked against the final agent name"
/// invariant. Exposed (doc-hidden) so integration tests can drive a
/// deterministic name drawer.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn claim_fresh_auto_named_agent(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_key: &str,
    project_id: i64,
    program: &str,
    model: &str,
    task_description: Option<&str>,
    attachments_policy: &str,
    registration_proof: Option<&str>,
    first_candidate: String,
    mut draw_name: impl FnMut() -> String,
) -> McpResult<mcp_agent_mail_db::AgentRow> {
    const CREATE_AGENT_TOOL_RETRIES: u32 = 4;
    let mut tried: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut candidate = first_candidate;
    for draw in 0..AUTO_NAME_MAX_DRAWS {
        ctx.checkpoint()?;
        if draw >= AUTO_NAME_SHORT_DRAWS {
            candidate =
                mcp_agent_mail_core::models::generate_extended_agent_name().map_err(|error| {
                    McpError::internal_error(format!(
                        "Could not generate random agent name suffix: {error}"
                    ))
                })?;
        } else if draw > 0 {
            candidate = draw_name();
        }
        // Case-insensitive uniqueness also applies to candidates within this
        // request. Repeated draws consume the finite draw budget, not another
        // database transaction or proof nonce, and cannot delay overflow.
        if !tried.insert(candidate.to_ascii_lowercase()) {
            continue;
        }

        // Proof gate per candidate: no-op when disabled, fail-closed (before
        // any DB write) when enabled.
        crate::proof_gate::enforce(
            ctx.cx(),
            pool,
            &crate::proof_gate::RegistrationRequest {
                agent_name: &candidate,
                project_key,
                program,
                model,
                granted_capabilities: DEFAULT_AGENT_CAPABILITIES,
                proof: registration_proof,
            },
        )
        .await?;

        // Same coarse RESOURCE_BUSY ladder as the explicit-name path (#98):
        // a Duplicate outcome is NOT retryable here — it is the redraw signal.
        let mut busy_attempt: u32 = 0;
        let out = loop {
            let out = mcp_agent_mail_db::queries::create_agent(
                ctx.cx(),
                pool,
                project_id,
                &candidate,
                program,
                model,
                task_description,
                Some(attachments_policy),
            )
            .await;

            let should_retry = matches!(&out, Outcome::Err(err) if is_register_retryable(err));
            if !should_retry || busy_attempt >= CREATE_AGENT_TOOL_RETRIES {
                break out;
            }
            tracing::warn!(
                attempt = busy_attempt,
                max = CREATE_AGENT_TOOL_RETRIES,
                agent = %candidate,
                "register_agent auto-name create: tool-layer retry on RESOURCE_BUSY"
            );
            let now_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0u64, |d| u64::from(d.subsec_nanos()));
            let sleep_ms = register_agent_retry_sleep_ms(busy_attempt, now_ns);
            // Thread sleep, NOT `asupersync::time::sleep` (GH#203 class); see
            // register_agent_db_with_retry.
            std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
            busy_attempt = busy_attempt.saturating_add(1);
        };

        match out {
            Outcome::Ok(row) => return Ok(row),
            Outcome::Err(mcp_agent_mail_db::DbError::Duplicate { .. }) => {
                tracing::info!(
                    project_id,
                    candidate = %candidate,
                    "register_agent: auto-generated name collided with an existing agent; \
                     redrawing instead of merging (GH#213)"
                );
            }
            Outcome::Err(other) => return Err(db_error_to_mcp_error(other)),
            Outcome::Cancelled(_) => return Err(McpError::request_cancelled()),
            Outcome::Panicked(p) => {
                return Err(McpError::internal_error(format!(
                    "Internal panic: {}",
                    p.message()
                )));
            }
        }
    }

    Err(legacy_tool_error(
        "CONFLICT",
        format!(
            "Could not auto-generate an unused agent name after {AUTO_NAME_MAX_DRAWS} draws \
             across the short and extended namespaces. \
             Retry, or pass an explicit unused `name`."
        ),
        true,
        json!({
            "project_id": project_id,
            "attempts": AUTO_NAME_MAX_DRAWS,
        }),
    ))
}

/// Build recovery status for the `health_check` response.
///
/// Returns `Some(RecoveryStatusResponse)` when the mailbox is not fully healthy,
/// so operators immediately see the current mode, owner, next action, and bundle path.
/// Returns `None` when the mailbox is healthy (no recovery context to surface).
fn build_recovery_status(config: &Config) -> Option<RecoveryStatusResponse> {
    use mcp_agent_mail_db::mailbox_verdict::{
        DurabilityState, VerdictOptions, compute_mailbox_verdict,
    };
    use mcp_agent_mail_db::pool::{
        MailboxOwnershipDisposition, inspect_mailbox_ownership, inspect_mailbox_recovery_lock,
        mailbox_owner_executable_deleted, resolve_mailbox_sqlite_path,
    };

    let resolved = resolve_mailbox_sqlite_path(&config.database_url).ok()?;
    let db_path = PathBuf::from(&resolved.canonical_path);
    let storage_root = &config.storage_root;

    // Recovery status is included in the request-path health_check response, so
    // keep the common healthy path bounded. Ownership discovery walks /proc and
    // is only needed once we know we will actually surface recovery context.
    let recovery_lock = inspect_mailbox_recovery_lock(&db_path);

    // Compute a fast verdict to get the durability state without archive and
    // ownership walks; full doctor/startup diagnostics still use the default
    // verdict options.
    let verdict = compute_mailbox_verdict(
        &config.database_url,
        storage_root.as_path(),
        &VerdictOptions {
            skip_integrity_check: true,
            ..VerdictOptions::fast()
        },
    );
    let durability = DurabilityState::from_mailbox_state(verdict.state);

    // GH#166: a deleted/replaced executable can own the mailbox locks while the
    // fast verdict still reads Healthy (fast verdicts skip the ownership walk).
    // That state blocks direct reservation/recovery paths, so health_check must
    // not report fully green. Probe the lock holders cheaply (no /proc/*/fd walk)
    // and keep building recovery context when an owner runs a deleted executable.
    let deleted_executable_owner =
        mailbox_owner_executable_deleted(&db_path, storage_root.as_path());

    if !recovery_lock.active
        && !deleted_executable_owner
        && (durability == DurabilityState::Healthy
            || recovery_verdict_is_archive_lag_only(&verdict))
    {
        return None;
    }

    let ownership = inspect_mailbox_ownership(&db_path, storage_root.as_path());
    let executable_deleted =
        ownership.disposition == MailboxOwnershipDisposition::DeletedExecutable;
    let mode = durability.to_string();

    let owner = match ownership.disposition {
        MailboxOwnershipDisposition::Unowned => "none".to_string(),
        MailboxOwnershipDisposition::ActiveOtherOwner => ownership.processes.first().map_or_else(
            || "active (unknown pid)".to_string(),
            |proc| format!("pid {} (active)", proc.pid),
        ),
        MailboxOwnershipDisposition::StaleLiveProcess => ownership.processes.first().map_or_else(
            || "stale (unknown pid)".to_string(),
            |proc| format!("pid {} (stale)", proc.pid),
        ),
        MailboxOwnershipDisposition::DeletedExecutable => ownership.processes.first().map_or_else(
            || "deleted executable".to_string(),
            |proc| format!("pid {} (deleted executable)", proc.pid),
        ),
        MailboxOwnershipDisposition::SplitBrain => format!(
            "split-brain ({} competing pids)",
            ownership.competing_pids.len()
        ),
    };

    let next_action = if executable_deleted {
        "Run `am service restart` to replace the deleted/stale owner executable \
         (do not run `am doctor repair`; it refuses a live owner)"
            .to_string()
    } else {
        match durability {
            DurabilityState::Healthy => "No action required".to_string(),
            DurabilityState::DegradedReadOnly => {
                if recovery_lock.active {
                    "Recovery in progress; wait for completion or check recovery lock holder"
                        .to_string()
                } else {
                    "Run `am doctor repair` to attempt automatic recovery".to_string()
                }
            }
            DurabilityState::Recovering => recovery_lock.pid.map_or_else(
                || "Recovery lock held but PID unknown; check for stale lock files".to_string(),
                |pid| {
                    format!("Recovery active (pid {pid}); wait for completion or investigate stall")
                },
            ),
            DurabilityState::Corrupt => {
                "Run `am doctor repair --yes` or restore from archive backup".to_string()
            }
        }
    };

    // Locate latest forensic bundle if one exists.
    let bundle_path = find_latest_forensic_bundle(storage_root.as_path(), &db_path);

    Some(RecoveryStatusResponse {
        mode,
        owner,
        next_action,
        bundle_path,
        recovery_lock_active: recovery_lock.active,
        recovery_lock_pid: recovery_lock.pid,
        executable_deleted,
    })
}

fn recovery_verdict_is_archive_lag_only(verdict: &mcp_agent_mail_db::MailboxHealthVerdict) -> bool {
    verdict.archive_drift.state == mcp_agent_mail_db::MailboxArchiveDriftState::DbAhead
        && verdict
            .probes
            .iter()
            .filter(|probe| !probe.passed)
            .all(|probe| probe.name == "archive_db_parity")
}

/// Find the most recently created forensic bundle directory.
fn find_latest_forensic_bundle(
    storage_root: &std::path::Path,
    db_path: &std::path::Path,
) -> Option<String> {
    let forensics_dir = if storage_root.is_dir() {
        storage_root.join("doctor").join("forensics")
    } else {
        db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("doctor")
            .join("forensics")
    };
    if !forensics_dir.is_dir() {
        return None;
    }
    // Walk one level: forensics/<db_family>/<bundle_name>/
    let mut latest: Option<(std::time::SystemTime, PathBuf)> = None;
    let Ok(families) = std::fs::read_dir(&forensics_dir) else {
        return None;
    };
    for family_entry in families.flatten() {
        let family_path = family_entry.path();
        if !family_path.is_dir() {
            continue;
        }
        let Ok(bundles) = std::fs::read_dir(&family_path) else {
            continue;
        };
        for bundle_entry in bundles.flatten() {
            let bundle_path = bundle_entry.path();
            if !bundle_path.is_dir() {
                continue;
            }
            let mtime = bundle_entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if latest.as_ref().is_none_or(|(prev, _)| mtime > *prev) {
                latest = Some((mtime, bundle_path));
            }
        }
    }
    latest.map(|(_, path)| path.display().to_string())
}

fn redact_database_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let authority_start = scheme_end + 3;
    let authority_end = url[authority_start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |offset| authority_start + offset);
    let authority = &url[authority_start..authority_end];
    let Some(at_pos) = authority.rfind('@') else {
        return url.to_string();
    };
    format!(
        "{}****{}",
        &url[..authority_start],
        &url[authority_start + at_pos..]
    )
}

const fn us_to_ms_ceil(us: u64) -> u64 {
    us.saturating_add(999).saturating_div(1000)
}

fn timeout_diagnostics_response(
    diagnostics: &mcp_agent_mail_core::metrics::TimeoutDiagnosticsSnapshot,
    coalescer_degraded_p99_bound_ms: u64,
) -> TimeoutDiagnosticsResponse {
    let dispatch = &diagnostics.blocking_dispatch;
    TimeoutDiagnosticsResponse {
        client_deadline_ms: us_to_ms_ceil(diagnostics.client_deadline_us),
        coalescer_degraded_p99_bound_ms,
        contended_path: diagnostics.stage.as_str().to_string(),
        stage_exceeded_client_deadline: diagnostics.stage_exceeded_budget,
        p99_window_secs: diagnostics.p99_window_secs,
        pool_acquire_p99_ms: us_to_ms_ceil(diagnostics.pool_acquire_p99_us),
        database_write_p99_ms: us_to_ms_ceil(diagnostics.database_write_p99_us),
        archive_wbq_p99_ms: us_to_ms_ceil(diagnostics.archive_wbq_p99_us),
        archive_commit_queue_p99_ms: us_to_ms_ceil(diagnostics.archive_commit_queue_p99_us),
        git_commit_p99_ms: us_to_ms_ceil(diagnostics.git_commit_p99_us),
        blocking_dispatch_inflight: dispatch.inflight,
        blocking_dispatch_zombies: dispatch.zombies,
        blocking_dispatch_timeouts_total: dispatch.timeouts_total,
    }
}

fn coalescer_latency_health_level(
    storage: &mcp_agent_mail_core::metrics::StorageMetricsSnapshot,
    configured_bound_ms: u64,
) -> mcp_agent_mail_core::HealthLevel {
    let coalescer_p99_us = storage.commit_queue_latency_recent_us.p99;
    let client_deadline_us =
        mcp_agent_mail_core::config::ECOSYSTEM_CLIENT_DEADLINE_MS.saturating_mul(1_000);
    let degraded_bound_us = configured_bound_ms
        .clamp(1, mcp_agent_mail_core::config::ECOSYSTEM_CLIENT_DEADLINE_MS)
        .saturating_mul(1_000);

    if coalescer_p99_us >= client_deadline_us {
        mcp_agent_mail_core::HealthLevel::Red
    } else if coalescer_p99_us >= degraded_bound_us {
        mcp_agent_mail_core::HealthLevel::Yellow
    } else {
        mcp_agent_mail_core::HealthLevel::Green
    }
}

/// Unfinished acquisitions are evidence that completed-wait histograms cannot
/// provide. A partial observation cannot establish that all observed locks are
/// healthy, but a known stalled waiter remains red even when other evidence is
/// missing. This does not diagnose a deadlock or attribute any particular call.
fn lock_wait_health_verdict(
    snapshot: &mcp_agent_mail_core::lock_order::LockActivitySnapshot,
) -> HealthVerdict {
    use mcp_agent_mail_core::HealthLevel;
    use mcp_agent_mail_core::lock_order::LOCK_WAIT_STALL_THRESHOLD;

    let stalled = snapshot
        .locks
        .iter()
        .filter(|lock| snapshot.available && lock.is_stalled(LOCK_WAIT_STALL_THRESHOLD))
        .count();
    let complete = snapshot.is_complete();
    let level = if stalled > 0 {
        HealthLevel::Red
    } else if complete {
        HealthLevel::Green
    } else {
        HealthLevel::Yellow
    };
    let detail = if stalled > 0 {
        let names = snapshot
            .locks
            .iter()
            .filter(|lock| lock.is_stalled(LOCK_WAIT_STALL_THRESHOLD))
            .take(4)
            .map(|lock| format!("{}#{}", lock.lock_name, lock.instance_id))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{stalled} instrumented lock(s) have an observed waiter blocked for at least {} s: {names}; inspect lock_activity holders and waiters; coverage_complete={complete}; this is not a deadlock proof",
            LOCK_WAIT_STALL_THRESHOLD.as_secs(),
        )
    } else if complete {
        format!(
            "no instrumented lock waiter observed at or above {} s; uninstrumented engine and filesystem waits are outside this observation",
            LOCK_WAIT_STALL_THRESHOLD.as_secs(),
        )
    } else {
        format!(
            "lock observation incomplete: available={}, busy_instances={}, omitted_active_instances={}, registrations_dropped={}; no clean lock-wait verdict established; inspect lock_activity for retained evidence",
            snapshot.available,
            snapshot.busy_instances,
            snapshot.omitted_active_instances,
            snapshot.registrations_dropped,
        )
    };
    HealthVerdict::new(level, true, detail)
}

/// Build the `health_check` retention block (GH#210).
///
/// Read-only: enumerates the same recovery-debris / direct-backup / staging
/// inventories `am doctor health` reports, through the single shared
/// implementation in the db crate. Only an in-memory mailbox is inapplicable.
/// A failed inventory is unavailable evidence and must degrade readiness, not
/// silently disappear from a green response. No accounting result authorizes
/// recovery or deletion.
fn health_check_retention_block(
    config: &Config,
) -> Result<Option<RetentionHealthResponse>, String> {
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&config.database_url) {
        return Ok(None);
    }
    let resolved = mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&config.database_url)
        .map_err(|error| format!("resolving retention mailbox: {error}"))?;
    let database_path = Path::new(&resolved.canonical_path);
    let live_database_bytes = std::fs::metadata(database_path).map_or(0, |meta| meta.len());
    // Same policy shape as the integrity guard's observe-and-alert sweep
    // (br-mudrv): keep_min/max_age plus the live-DB-scaled byte ceiling.
    let policy = mcp_agent_mail_db::recovery_retention::RetentionPolicy {
        keep_min: usize::try_from(config.doctor_retention_keep_min).unwrap_or(usize::MAX),
        max_age_secs: config.doctor_retention_max_age_secs,
        max_total_bytes_per_category:
            mcp_agent_mail_db::recovery_retention::effective_byte_budget_per_category(
                config.doctor_retention_max_bytes_per_category,
                live_database_bytes,
            ),
    };
    let now_us = mcp_agent_mail_db::now_micros();
    let stats = mcp_agent_mail_db::recovery_retention::retention_resident_stats(
        &config.storage_root,
        database_path,
        Some((policy, now_us)),
    )
    .map_err(|error| format!("inspecting retention footprint: {error}"))?;
    let staging = mcp_agent_mail_db::recovery_retention::staging::assess_automatic_backup_staging(
        database_path,
        stats.proactive_backup_staging,
    )
    .map_err(|error| format!("automatic backup staging assessment unavailable: {error}"))?;
    let reclaimable_attention = stats.reclaimable_attention(config.doctor_retention_alert_bytes);
    let resident_attention = stats.resident_attention(config.doctor_retention_alert_bytes);
    Ok(Some(RetentionHealthResponse {
        resident_bytes: stats.resident_bytes,
        resident_bytes_by_category: stats
            .resident_bytes_by_category
            .iter()
            .map(|(category, bytes)| ((*category).to_string(), *bytes))
            .collect(),
        reclaimable_staging_bytes: stats.reclaimable_staging_bytes,
        reclaimable_bytes: stats.reclaimable_bytes,
        live_database_bytes: stats.live_database_bytes,
        reclaimable_attention,
        resident_attention,
        automatic_backup_staging: Some(BackupStagingHealthResponse::from_assessment(staging)),
    }))
}

/// What is wrong with the message files in the archive, or `None`.
fn message_files_health(storage_root: &Path) -> Option<HealthVerdict> {
    use mcp_agent_mail_core::HealthLevel;
    use mcp_agent_mail_db::id_floor;

    if let Some(refusal) = id_floor::archive_scan_refusal(storage_root) {
        return Some(HealthVerdict::new(
            HealthLevel::Red,
            false,
            format!(
                "send_message and reply_message are refused: the message ids already used in the \
                 archive cannot be read ({refusal}); repair that path or move it out of the \
                 messages directory, the next send checks again"
            ),
        ));
    }
    let damaged = id_floor::damaged_message_files(storage_root);
    let first = damaged.first()?;
    Some(HealthVerdict::new(
        HealthLevel::Yellow,
        false,
        format!(
            "{} damaged message file(s) in the archive, e.g. {}: mail continues and the ids stay \
             reserved, but these archive copies are unusable until they are put back from the \
             archive's Git history or a backup",
            damaged.len(),
            first.display()
        ),
    ))
}

/// Retention is operational degradation, never a live-corruption verdict.
/// Keep an explicit contributor even when the byte inventory could not run.
fn retention_health_verdict(
    retention: &Result<Option<RetentionHealthResponse>, String>,
) -> HealthVerdict {
    use mcp_agent_mail_core::HealthLevel;
    match retention {
        Err(error) => HealthVerdict::new(
            HealthLevel::Yellow,
            false,
            format!(
                "retention inventory unavailable: {error}; inspect mailbox paths and permissions; no clean footprint was established"
            ),
        ),
        Ok(None) => HealthVerdict::new(
            HealthLevel::Green,
            false,
            "in-memory mailbox has no filesystem retention footprint",
        ),
        Ok(Some(retention)) => {
            let staging = retention.automatic_backup_staging.as_ref();
            let staging_refusal = staging.and_then(|assessment| assessment.refusal.as_deref());
            let attention = retention.resident_attention
                || retention.reclaimable_attention
                || staging_refusal.is_some()
                || staging.is_none();
            let live_database = retention
                .live_database_bytes
                .map_or_else(|| "unavailable".to_string(), |bytes| bytes.to_string());
            let next_step = match staging_refusal {
                Some(reason) => format!(
                    "automatic backups refused: {reason}; {}",
                    mcp_agent_mail_db::recovery_retention::staging::STAGING_REMEDIATION
                ),
                None if staging.is_none() => "automatic backup staging assessment unavailable; request a fresh health check before treating backups as available".to_string(),
                None if attention => "inspect `am doctor health` and `am doctor reclaim --dry-run`; consolidation preserves evidence and does not free disk space; this is not database corruption".to_string(),
                None => "staging budget permits an attempt; retention is below the configured alert thresholds, or byte alerts are disabled".to_string(),
            };
            HealthVerdict::new(
                if attention {
                    HealthLevel::Yellow
                } else {
                    HealthLevel::Green
                },
                false,
                format!(
                    "resident_bytes={} live_database_bytes={} reclaimable_bytes={} resident_attention={} reclaimable_attention={} retained_staging_artifacts={}; {}",
                    retention.resident_bytes,
                    live_database,
                    retention.reclaimable_bytes,
                    retention.resident_attention,
                    retention.reclaimable_attention,
                    staging.map_or_else(
                        || "unavailable".to_string(),
                        |assessment| assessment.retained_artifacts.to_string()
                    ),
                    next_step,
                ),
            )
        }
    }
}

fn percentage_clamped(value: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }

    let pct = (u128::from(value) * 100).saturating_div(u128::from(total));
    u64::try_from(pct.min(100)).unwrap_or(100)
}

const HEALTH_CHECK_SYNC_DB_BUSY_TIMEOUT_MS: u32 = 5_000;
const HEALTH_CHECK_REQUIRED_TABLES: &[&str] =
    &["projects", "agents", "messages", "message_recipients"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticReadinessResponse {
    pub status: String,
    pub detail: String,
    /// Observed excess of SQLite messages over canonical archive messages.
    /// This is an inventory count, not proof of which message IDs are missing.
    /// Absent when parity was skipped or the inventory could not be inspected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_message_gap: Option<u64>,
}

/// One independent health verdict (br-bvq1x.3.1 / C1).
///
/// `health_check` is decomposed into several of these so a green top-level
/// result can never coexist with a broken critical subsystem. Each carries a
/// tri-state `status` (`green`/`yellow`/`red`), a human detail, and whether it
/// is `critical` (a red critical verdict forces the top-level not-green).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthVerdict {
    pub status: String,
    pub detail: String,
    pub critical: bool,
}

impl HealthVerdict {
    fn new(
        level: mcp_agent_mail_core::HealthLevel,
        critical: bool,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            status: level.as_str().to_string(),
            detail: detail.into(),
            critical,
        }
    }

    fn level(&self) -> mcp_agent_mail_core::HealthLevel {
        match self.status.as_str() {
            "red" => mcp_agent_mail_core::HealthLevel::Red,
            "yellow" => mcp_agent_mail_core::HealthLevel::Yellow,
            _ => mcp_agent_mail_core::HealthLevel::Green,
        }
    }
}

/// The decomposed, independent verdicts that roll up into the top-level
/// `health_check` result. The top-level can never be greener than the weakest
/// critical verdict here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthVerdicts {
    /// JSON-RPC decode/protocol path is functional (sourced from C3 logic).
    pub transport_health: HealthVerdict,
    /// Database open/connectivity is healthy.
    pub db_health: HealthVerdict,
    /// The write path is usable: required schema present, not read-only/corrupt
    /// (sourced from C2 logic).
    pub write_health: HealthVerdict,
    /// Search/archive semantic readiness (the legacy bundled check).
    pub semantic_readiness: HealthVerdict,
    /// Git archive vs `SQLite` index parity.
    pub archive_db_parity: HealthVerdict,
    /// The doctor surface can operate (storage root writable).
    pub doctor_readiness: HealthVerdict,
    /// The latest full `PRAGMA integrity_check` is usable evidence.
    pub integrity_check: HealthVerdict,
}

impl HealthVerdicts {
    const fn all(&self) -> [&HealthVerdict; 7] {
        [
            &self.transport_health,
            &self.db_health,
            &self.write_health,
            &self.semantic_readiness,
            &self.archive_db_parity,
            &self.doctor_readiness,
            &self.integrity_check,
        ]
    }

    /// Names of the verdicts that are not green, worst first, so the response
    /// can point at the failing subsystem.
    fn failing_names(&self) -> Vec<String> {
        let mut named: Vec<(&str, mcp_agent_mail_core::HealthLevel)> = Vec::new();
        let labelled: [(&str, &HealthVerdict); 7] = [
            ("transport_health", &self.transport_health),
            ("db_health", &self.db_health),
            ("write_health", &self.write_health),
            ("semantic_readiness", &self.semantic_readiness),
            ("archive_db_parity", &self.archive_db_parity),
            ("doctor_readiness", &self.doctor_readiness),
            ("integrity_check", &self.integrity_check),
        ];
        for (name, verdict) in labelled {
            if verdict.level() != mcp_agent_mail_core::HealthLevel::Green {
                named.push((name, verdict.level()));
            }
        }
        named.sort_by_key(|entry| std::cmp::Reverse(entry.1 as u8));
        named
            .into_iter()
            .map(|(name, _)| name.to_string())
            .collect()
    }

    /// The strict roll-up level: the worst of all critical verdicts (so a red
    /// `db_health` or `write_health` can never present as green).
    fn rollup_level(&self) -> mcp_agent_mail_core::HealthLevel {
        self.all()
            .into_iter()
            .filter(|v| v.critical)
            .map(HealthVerdict::level)
            .max_by_key(|level| *level as u8)
            .unwrap_or(mcp_agent_mail_core::HealthLevel::Green)
    }
}

/// Which subsystem a failed `semantic_readiness` detail implicates. Classifies
/// the stable detail strings emitted by `health_check_semantic_readiness` (the
/// same approach the A1 taxonomy uses on DB error strings) so we can route a
/// bundled failure to the right decomposed verdict without refactoring the
/// probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SemanticVerdictKind {
    Ok,
    Warn,
    DbConnectivity,
    SchemaMissing,
    ArchiveParity,
}

fn classify_semantic_failure(status: &str, detail: &str) -> SemanticVerdictKind {
    match status {
        "ok" => SemanticVerdictKind::Ok,
        "warn" => SemanticVerdictKind::Warn,
        _ => {
            let d = detail.to_ascii_lowercase();
            if d.contains("missing required health_check tables") {
                SemanticVerdictKind::SchemaMissing
            } else if d.contains("archive inventory is ahead") {
                SemanticVerdictKind::ArchiveParity
            } else {
                // Path resolution, missing file, connectivity probe, schema
                // inspection failures all point at the DB open/connect surface.
                SemanticVerdictKind::DbConnectivity
            }
        }
    }
}

/// Lightweight `transport_health` probe (sourced from C3 / `am doctor
/// mcp-selftest`): confirm the JSON-RPC decode path round-trips a canonical
/// `initialize` envelope. Pure CPU; safe to run on every `health_check`. The
/// authoritative transport check remains `am doctor mcp-selftest`.
fn probe_transport_decode() -> Result<(), String> {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2024-11-05" },
    });
    let encoded =
        serde_json::to_string(&request).map_err(|e| format!("JSON-RPC encode failed: {e}"))?;
    let decoded: serde_json::Value =
        serde_json::from_str(&encoded).map_err(|e| format!("JSON-RPC decode failed: {e}"))?;
    if decoded.get("method").and_then(serde_json::Value::as_str) == Some("initialize") {
        Ok(())
    } else {
        Err("JSON-RPC round-trip lost the method field".to_string())
    }
}

/// Lightweight `doctor_readiness` probe: the storage root must exist as a
/// directory for the doctor surface to operate. Non-mutating (no probe file).
fn probe_doctor_readiness(config: &Config) -> Result<(), String> {
    let root = &config.storage_root;
    if root.is_dir() {
        Ok(())
    } else if root.exists() {
        Err(format!(
            "storage root {} exists but is not a directory",
            root.display()
        ))
    } else {
        Err(format!(
            "storage root {} does not exist yet",
            root.display()
        ))
    }
}

const fn archive_writes_pending(lag: &mcp_agent_mail_storage::ArchiveLagSnapshot) -> bool {
    lag.backlog_depth > 0
        || lag.coalescer_pending > 0
        || lag.wbq_depth > 0
        || lag.wbq_inflight_oldest_age_us > 0
        || lag.wbq_inflight_execution_us > 0
        || lag.oldest_unmaterialized_us > 0
}

const MAX_ARCHIVE_GAP_OBSERVATIONS: usize = 64;
const MAX_ARCHIVE_GAP_GENERATION_BYTES: usize = 256;
const ARCHIVE_GAP_CRITICAL_AGE: std::time::Duration = std::time::Duration::from_mins(30);

#[derive(Debug, PartialEq, Eq)]
struct ArchiveGapMailbox {
    database_url: String,
    storage_root: PathBuf,
}

impl ArchiveGapMailbox {
    fn from_config(config: &Config) -> Self {
        Self {
            database_url: config.database_url.clone(),
            storage_root: config.storage_root.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ArchiveGapGeneration {
    token: String,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

#[derive(Debug)]
struct ArchiveGapProbe {
    generation: ArchiveGapGeneration,
    observed_at: std::time::Instant,
}

#[derive(Debug)]
struct ArchiveGapObservation {
    mailbox: ArchiveGapMailbox,
    generation: ArchiveGapGeneration,
    gap: u64,
    since: std::time::Instant,
    last_observed: std::time::Instant,
    queue_unknown: bool,
}

/// Bounded observational state only: eviction forgets an age, never mailbox
/// data or a recovery authority. A generation token must come from the same
/// read-only statement that supplied the inventory, and is never seeded here.
#[derive(Debug, Default)]
struct ArchiveGapTracker {
    observations: std::collections::VecDeque<ArchiveGapObservation>,
}

impl ArchiveGapTracker {
    fn observe(
        &mut self,
        mailbox: ArchiveGapMailbox,
        generation: Option<&ArchiveGapGeneration>,
        gap: Option<u64>,
        archive_pending: bool,
        now: std::time::Instant,
    ) -> Option<std::time::Duration> {
        let previous = self
            .observations
            .iter()
            .position(|observation| observation.mailbox == mailbox)
            .and_then(|index| self.observations.remove(index));
        let generation = generation.filter(|generation| {
            !generation.token.trim().is_empty()
                && generation.token.len() <= MAX_ARCHIVE_GAP_GENERATION_BYTES
        })?;
        let gap = gap.filter(|gap| *gap > 0)?;
        if archive_pending {
            return None;
        }
        if previous
            .as_ref()
            .is_some_and(|previous| now < previous.last_observed)
        {
            // A slower, older probe must not restart the clock in the past:
            // that would manufacture a critical age on the next fresh probe.
            return None;
        }
        let since = previous
            .filter(|previous| previous.generation == *generation && gap >= previous.gap)
            .map_or(now, |previous| {
                if previous.queue_unknown {
                    let confirmed_age = previous
                        .last_observed
                        .saturating_duration_since(previous.since);
                    now.checked_sub(confirmed_age).unwrap_or(now)
                } else {
                    previous.since
                }
            });
        let age = now.saturating_duration_since(since);
        if self.observations.len() >= MAX_ARCHIVE_GAP_OBSERVATIONS {
            let _ = self.observations.pop_front();
        }
        self.observations.push_back(ArchiveGapObservation {
            mailbox,
            generation: generation.clone(),
            gap,
            since,
            last_observed: now,
            queue_unknown: false,
        });
        Some(age)
    }

    fn observe_unknown_queue(
        &mut self,
        mailbox: &ArchiveGapMailbox,
        generation: Option<&ArchiveGapGeneration>,
        gap: Option<u64>,
        now: std::time::Instant,
    ) -> Option<std::time::Duration> {
        let index = self
            .observations
            .iter()
            .position(|previous| previous.mailbox == *mailbox)?;
        let previous = self.observations.get_mut(index)?;
        let age = previous
            .last_observed
            .saturating_duration_since(previous.since);
        if now < previous.last_observed {
            return Some(age);
        }
        // Freeze the last confirmed age, including when source evidence is
        // missing. Neither repeated unknowns nor resumption may age this gap.
        previous.since = now.checked_sub(age).unwrap_or(now);
        previous.last_observed = now;
        previous.queue_unknown = true;
        let Some((generation, gap)) = generation.zip(gap) else {
            return Some(age);
        };
        if generation != &previous.generation || gap == 0 || gap < previous.gap {
            // Actual source replacement or inventory progress can clear the
            // earlier failure; a busy queue alone cannot.
            self.observations.remove(index);
            return None;
        }
        previous.gap = gap;
        Some(age)
    }
}

fn observe_idle_archive_gap(
    config: &Config,
    probe: Option<&ArchiveGapProbe>,
    semantic: &SemanticReadinessResponse,
    archive_pending: Option<bool>,
) -> Option<std::time::Duration> {
    static TRACKER: std::sync::OnceLock<std::sync::Mutex<ArchiveGapTracker>> =
        std::sync::OnceLock::new();
    let tracker = TRACKER.get_or_init(|| std::sync::Mutex::new(ArchiveGapTracker::default()));
    let mut observations = tracker.lock().unwrap_or_else(|poisoned| {
        let mut observations = poisoned.into_inner();
        // A partially updated observation must never supply a critical age.
        observations.observations.clear();
        tracker.clear_poison();
        observations
    });
    let mailbox = ArchiveGapMailbox::from_config(config);
    let generation = probe.map(|probe| &probe.generation);
    let now = probe.map_or_else(std::time::Instant::now, |probe| probe.observed_at);
    match archive_pending {
        Some(pending) => observations.observe(
            mailbox,
            generation,
            semantic.archive_message_gap,
            pending,
            now,
        ),
        None => observations.observe_unknown_queue(
            &mailbox,
            generation,
            semantic.archive_message_gap,
            now,
        ),
    }
}

fn apply_idle_archive_gap_health(
    semantic: &mut SemanticReadinessResponse,
    verdicts: &mut HealthVerdicts,
    archive_pending: bool,
    idle_gap_age: Option<std::time::Duration>,
) {
    use mcp_agent_mail_core::HealthLevel::{Red, Yellow};

    if archive_pending || semantic.archive_message_gap.is_none_or(|gap| gap == 0) {
        return;
    }
    let persistent = idle_gap_age.is_some_and(|age| age >= ARCHIVE_GAP_CRITICAL_AGE);
    let level = if persistent || verdicts.archive_db_parity.level() == Red {
        Red
    } else {
        Yellow
    };
    let observation = idle_gap_age.map_or_else(
        || "idle gap age is unavailable without a verified database generation".to_string(),
        |age| {
            format!(
                "idle inventory gap has not decreased across observations for {} ms{}",
                age.as_millis(),
                if persistent {
                    "; persistent archive convergence failure (30-minute bound)"
                } else {
                    ""
                }
            )
        },
    );
    let detail = format!("{}; {observation}", verdicts.archive_db_parity.detail);
    verdicts.archive_db_parity = HealthVerdict::new(level, true, detail.clone());
    // Apply after decomposition: an archive gap must not be misclassified as
    // a database connectivity failure merely because readiness is degraded.
    // Preserve an existing stronger failure and its diagnostic. If the gap
    // escalates a prior warning, retain that warning's reason as well.
    if verdicts.semantic_readiness.level() < level {
        let detail = if semantic.status == "ok" {
            detail
        } else {
            format!("{}; {detail}", semantic.detail)
        };
        verdicts.semantic_readiness = HealthVerdict::new(level, false, detail.clone());
        semantic.status = if level == Red { "fail" } else { "warn" }.to_string();
        semantic.detail = detail;
    }
}

fn archive_parity_health_verdict(
    semantic: &SemanticReadinessResponse,
    kind: SemanticVerdictKind,
    archive_drain_stall: Option<&str>,
    archive_pending: bool,
) -> HealthVerdict {
    use mcp_agent_mail_core::HealthLevel::{Green, Red, Yellow};

    if kind == SemanticVerdictKind::ArchiveParity {
        HealthVerdict::new(Red, true, semantic.detail.clone())
    } else if let Some(stall) = archive_drain_stall {
        // br-kp1in.23: write-behind lag is tolerable only while it converges.
        // A drain that completes nothing leaves every queued write without an
        // archive copy indefinitely, so parity is broken, not lagging.
        HealthVerdict::new(
            Red,
            true,
            format!(
                "archive write-behind drain stalled ({stall}); queued archive writes will not \
                 land until the drain recovers ({})",
                semantic.detail
            ),
        )
    } else if let Some(gap) = semantic.archive_message_gap.filter(|gap| *gap > 0)
        && !archive_pending
    {
        // Inventory and queue observations are not atomic: a writer can finish
        // between the probes. Report unverified convergence, not corruption.
        // A later aligned inventory clears the observation. The generation-
        // scoped tracker separately escalates a persistent nonshrinking gap.
        HealthVerdict::new(
            Yellow,
            true,
            format!(
                "sqlite inventory exceeds the canonical archive by {gap} message(s) with no \
                 pending archive writes observed; convergence is unverified; inspect message \
                 reconciliation before archive-only recovery ({})",
                semantic.detail
            ),
        )
    } else {
        // Never assert bare alignment: the git archive legitimately trails the
        // live SQLite index under write-behind flush, so a green parity verdict
        // must DISCLOSE the actual inventory (carried in the semantic readiness
        // detail) instead of claiming "aligned" over counts an operator can see
        // disagree (bead hfdt-p311n). Green stays correct for within-tolerance
        // write-behind drift; it just no longer hides it behind a false claim.
        HealthVerdict::new(
            Green,
            true,
            format!(
                "git archive/sqlite index within write-behind tolerance ({})",
                semantic.detail
            ),
        )
    }
}

fn archive_drain_stall_detail(
    lag: &mcp_agent_mail_storage::ArchiveLagSnapshot,
    critical_us: u64,
) -> Option<String> {
    (lag.wbq_inflight_execution_us >= critical_us
        || lag.wbq_since_progress_us >= critical_us
        || lag.coalescer_since_progress_us >= critical_us)
        .then(|| {
            // Preserve the publication-fence diagnosis for both the WBQ and
            // coalescer: either worker can be blocked by the same holder.
            let fence_holder = mcp_agent_mail_storage::archive_publication_fence_holder()
                .map_or_else(String::new, |holder| {
                    format!("; archive publication fence held by {holder}")
                });
            format!(
                "wbq depth {}, in-flight batch executing {} ms, no completed op for {} ms; \
                 coalescer pending {}, no committed request for {} ms; critical bound {} ms{fence_holder}",
                lag.wbq_depth,
                lag.wbq_inflight_execution_us / 1_000,
                lag.wbq_since_progress_us / 1_000,
                lag.coalescer_pending,
                lag.coalescer_since_progress_us / 1_000,
                critical_us / 1_000,
            )
        })
}

fn apply_archive_sample_unavailable(
    verdicts: &mut HealthVerdicts,
    lock: &str,
    last_confirmed_idle_gap_age: Option<std::time::Duration>,
) {
    use mcp_agent_mail_core::HealthLevel::{Red, Yellow};

    let floor = if last_confirmed_idle_gap_age.is_some_and(|age| age >= ARCHIVE_GAP_CRITICAL_AGE) {
        Red
    } else {
        Yellow
    };
    let level = verdicts.archive_db_parity.level().max(floor);
    let prior_gap = last_confirmed_idle_gap_age.map_or_else(String::new, |age| {
        format!(
            "; last confirmed idle inventory gap age {} ms (paused while queue evidence is unavailable)",
            age.as_millis()
        )
    });
    verdicts.archive_db_parity = HealthVerdict::new(
        level,
        true,
        format!(
            "{}; archive lag sample unavailable at {lock}; queue convergence is unverified{prior_gap}",
            verdicts.archive_db_parity.detail
        ),
    );
}

/// Decompose the bundled health signals into independent verdicts
/// (br-bvq1x.3.1 / C1). The strict roll-up over the critical verdicts is what
/// prevents a green top-level result from coexisting with a broken write or
/// transport path.
fn compute_health_verdicts(
    config: &Config,
    pool_present: bool,
    semantic: &SemanticReadinessResponse,
    integrity: &mcp_agent_mail_db::IntegrityMetrics,
    archive_drain_stall: Option<&str>,
    archive_pending: bool,
) -> HealthVerdicts {
    use mcp_agent_mail_core::HealthLevel::{Green, Red, Yellow};
    let kind = classify_semantic_failure(&semantic.status, &semantic.detail);

    let semantic_level = match semantic.status.as_str() {
        "ok" => Green,
        "warn" => Yellow,
        _ => Red,
    };
    let semantic_readiness = HealthVerdict::new(semantic_level, false, semantic.detail.clone());

    let db_health = if !pool_present {
        HealthVerdict::new(Red, true, "database pool bootstrap failed")
    } else if kind == SemanticVerdictKind::DbConnectivity {
        HealthVerdict::new(Red, true, semantic.detail.clone())
    } else if kind == SemanticVerdictKind::Warn {
        HealthVerdict::new(Yellow, true, semantic.detail.clone())
    } else {
        HealthVerdict::new(Green, true, "database open/connectivity healthy")
    };

    // write_health is the lightweight schema-writability proxy (C2-sourced):
    // the required tables must be present to accept writes. Deeper write-path
    // liveness is the authoritative `am doctor write-selftest`. The recovery
    // mode is surfaced separately in the `recovery` field rather than gated
    // here, because the fast recovery probe can report degraded for healthy
    // external/test databases (the same false positive `semantic_readiness`
    // skips).
    let write_health = if kind == SemanticVerdictKind::SchemaMissing {
        HealthVerdict::new(Red, true, semantic.detail.clone())
    } else {
        HealthVerdict::new(Green, true, "write path schema present and writable")
    };

    let archive_db_parity =
        archive_parity_health_verdict(semantic, kind, archive_drain_stall, archive_pending);

    let transport_health = match probe_transport_decode() {
        Ok(()) => HealthVerdict::new(Green, true, "JSON-RPC decode path functional"),
        Err(detail) => HealthVerdict::new(Red, true, detail),
    };

    let doctor_readiness = match probe_doctor_readiness(config) {
        Ok(()) => HealthVerdict::new(Green, false, "storage root writable; doctor can operate"),
        Err(detail) => HealthVerdict::new(Yellow, false, detail),
    };

    let integrity_check = integrity_health_verdict(
        config,
        integrity,
        mcp_agent_mail_core::global_metrics()
            .db
            .integrity_guard_first_check_due_us
            .load(),
    );

    HealthVerdicts {
        transport_health,
        db_health,
        write_health,
        semantic_readiness,
        archive_db_parity,
        doctor_readiness,
        integrity_check,
    }
}

/// Convert the process-local integrity evidence into a strict health verdict.
///
/// A clean quick/incremental check cannot clear a failed full check: the full
/// outcome remains red until another complete `PRAGMA integrity_check` passes.
/// Conversely, before a full check has completed, health is deliberately
/// yellow rather than falsely green about evidence it does not have.
fn integrity_health_verdict(
    config: &Config,
    metrics: &mcp_agent_mail_db::IntegrityMetrics,
    first_check_due_us: u64,
) -> HealthVerdict {
    use mcp_agent_mail_core::HealthLevel::{Green, Red, Yellow};
    use mcp_agent_mail_db::IntegrityCheckOutcome::{Failed, Passed, Unknown};

    match metrics.last_full_check_outcome {
        Failed => HealthVerdict::new(
            Red,
            true,
            format!(
                "latest full integrity_check failed at {}; a later quick check cannot clear it",
                metrics.last_full_check_ts
            ),
        ),
        Unknown | Passed if metrics.last_check_outcome == Failed => HealthVerdict::new(
            Red,
            true,
            format!(
                "latest {} failed at {}; full integrity_check evidence is required",
                metrics
                    .last_check_kind
                    .map_or_else(|| "integrity probe".to_string(), |kind| kind.to_string()),
                metrics.last_check_ts
            ),
        ),
        Unknown | Passed if !config.integrity_guard_enabled => HealthVerdict::new(
            Yellow,
            true,
            "periodic integrity checks, automatic backups and database maintenance disabled by configuration (INTEGRITY_GUARD_ENABLED=false)",
        ),
        Unknown => {
            let detail = if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(
                &config.database_url,
            ) {
                "no full PRAGMA integrity_check has completed; the periodic guard does not run for an in-memory DATABASE_URL".to_string()
            } else if config.integrity_check_interval_hours == 0 {
                "no full PRAGMA integrity_check has completed; periodic full checking disabled by configuration (INTEGRITY_CHECK_INTERVAL_HOURS=0); quick checks remain enabled".to_string()
            } else {
                let startup = if config.integrity_check_on_startup {
                    "no full PRAGMA integrity_check has completed in this process"
                } else {
                    "startup integrity check skipped by configuration (INTEGRITY_CHECK_ON_STARTUP=false)"
                };
                if first_check_due_us == 0 {
                    format!(
                        "{startup}; first periodic check has not been scheduled by a running integrity guard"
                    )
                } else {
                    let due = i64::try_from(first_check_due_us).unwrap_or(i64::MAX);
                    let when = mcp_agent_mail_db::micros_to_iso(due);
                    let pending = if due <= mcp_agent_mail_db::now_micros() {
                        "; awaiting the first successful full result"
                    } else {
                        ""
                    };
                    format!("{startup}; first periodic check due at {when}{pending}")
                }
            };
            HealthVerdict::new(Yellow, true, detail)
        }
        Passed if metrics.last_check_outcome == Unknown => HealthVerdict::new(
            Yellow,
            true,
            "full integrity_check evidence changed while the current probe outcome was unavailable",
        ),
        // GH#291: the full check is accepted, but the mailbox carries pages
        // nothing references and nothing ever wrote. Advisory, not critical.
        Passed if metrics.never_written_orphan_pages > 0 => HealthVerdict::new(
            Yellow,
            false,
            format!(
                "full integrity_check passed at {}; {} never-written orphan page(s) are leaked \
                 space, not data damage (each is proven zero-filled and unreferenced); a \
                 VACUUM-class rewrite reclaims them",
                metrics.last_full_check_ts, metrics.never_written_orphan_pages
            ),
        ),
        Passed => HealthVerdict::new(
            Green,
            true,
            format!(
                "full integrity_check passed at {}; latest {} also passed",
                metrics.last_full_check_ts,
                metrics
                    .last_check_kind
                    .map_or_else(|| "integrity probe".to_string(), |kind| kind.to_string())
            ),
        ),
    }
}

fn resolve_health_check_sqlite_path(database_url: &str) -> Result<Option<PathBuf>, String> {
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(database_url) {
        return Ok(None);
    }

    let Some(sqlite_path) =
        mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(database_url)
    else {
        return Err(format!(
            "cannot resolve sqlite path from DATABASE_URL {database_url}"
        ));
    };
    let raw = sqlite_path.to_string_lossy().into_owned();
    let normalized = mcp_agent_mail_db::pool::normalize_sqlite_path_for_pool_key(&raw);
    if normalized != raw {
        return Ok(Some(PathBuf::from(normalized)));
    }

    let relative_path = Path::new(&raw);
    if relative_path.is_absolute() || raw.starts_with("./") || raw.starts_with("../") {
        return Ok(Some(PathBuf::from(raw)));
    }

    if !relative_path.exists() {
        let absolute_candidate = Path::new("/").join(relative_path);
        if absolute_candidate.exists() {
            return Ok(Some(absolute_candidate));
        }
    }

    Ok(Some(PathBuf::from(raw)))
}

fn open_health_check_sync_db_connection(path: &Path) -> Result<DbConn, String> {
    let display = path.display().to_string();
    let conn = mcp_agent_mail_db::pool::open_guarded_read_only_franken_existing_file(
        path,
        "tool health_check semantic-readiness probe",
    )
    .map_err(|err| format!("open sqlite file {display} for health_check: {err}"))?;
    conn.execute_raw(&format!(
        "PRAGMA busy_timeout = {HEALTH_CHECK_SYNC_DB_BUSY_TIMEOUT_MS};"
    ))
    .map_err(|err| {
        format!(
            "configure sqlite busy_timeout={HEALTH_CHECK_SYNC_DB_BUSY_TIMEOUT_MS} on {display}: {err}"
        )
    })?;
    Ok(conn)
}

fn semantic_readiness_response(
    status: &str,
    detail: impl Into<String>,
) -> SemanticReadinessResponse {
    SemanticReadinessResponse {
        status: status.to_string(),
        detail: detail.into(),
        archive_message_gap: None,
    }
}

fn health_check_semantic_readiness(
    config: &Config,
    observed_generation: &mut Option<ArchiveGapProbe>,
) -> SemanticReadinessResponse {
    *observed_generation = None;
    let sqlite_path = match resolve_health_check_sqlite_path(&config.database_url) {
        Ok(path) => path,
        Err(error) => return semantic_readiness_response("fail", error),
    };

    let Some(sqlite_path) = sqlite_path else {
        return semantic_readiness_response(
            "ok",
            "Skipped semantic readiness archive parity for in-memory database",
        );
    };

    if !crate::tool_util::archive_storage_root_is_authoritative_for_sqlite_path(
        &config.storage_root,
        &sqlite_path,
    ) {
        return semantic_readiness_response(
            "ok",
            format!(
                "Skipped semantic readiness archive parity because SQLite database {} is outside the default mailbox root {}",
                sqlite_path.display(),
                config.storage_root.display()
            ),
        );
    }

    if !sqlite_path.exists() {
        return semantic_readiness_response(
            "fail",
            format!(
                "SQLite database is missing at {}; health_check refuses to initialize the mailbox",
                sqlite_path.display()
            ),
        );
    }

    #[cfg(unix)]
    let source_identity_before = std::fs::metadata(&sqlite_path).ok();
    let conn = match open_health_check_sync_db_connection(&sqlite_path) {
        Ok(conn) => conn,
        Err(error) => {
            let status = if mcp_agent_mail_db::is_lock_error(&error) {
                "warn"
            } else {
                "fail"
            };
            return semantic_readiness_response(status, error);
        }
    };
    if let Err(error) = conn.query_sync("SELECT 1", &[]) {
        let error = error.to_string();
        let status = if mcp_agent_mail_db::is_lock_error(&error) {
            "warn"
        } else {
            "fail"
        };
        return semantic_readiness_response(
            status,
            format!("sqlite connectivity probe failed during health_check: {error}"),
        );
    }

    let rows = match conn.query_sync(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
        &[],
    ) {
        Ok(rows) => rows,
        Err(error) => {
            return semantic_readiness_response(
                "fail",
                format!("failed to inspect sqlite schema during health_check: {error}"),
            );
        }
    };
    let present = rows
        .into_iter()
        .filter_map(|row| row.get_named::<String>("name").ok())
        .collect::<std::collections::BTreeSet<_>>();
    let missing_tables = HEALTH_CHECK_REQUIRED_TABLES
        .iter()
        .copied()
        .filter(|name| !present.contains(*name))
        .collect::<Vec<_>>();
    if !missing_tables.is_empty() {
        return semantic_readiness_response(
            "fail",
            format!(
                "sqlite schema missing required health_check tables: {}",
                missing_tables.join(", ")
            ),
        );
    }

    let archive = crate::tool_util::read_archive_inventory(&config.storage_root);
    let inventory_sql = "SELECT \
            (SELECT COUNT(*) FROM projects) AS project_count, \
            (SELECT COUNT(*) FROM agents) AS agent_count, \
            (SELECT COUNT(*) FROM messages) AS message_count, \
            COALESCE((SELECT MAX(id) FROM messages), 0) AS max_id";
    // Counts and generation must share one statement snapshot: a later
    // autocommit identity read could attach an older gap to a recovered DB.
    // Legacy/unreadable identity remains unknown and never seeds a token.
    let observed_at = std::time::Instant::now();
    let inventory = if cfg!(unix) && present.contains("db_identity") {
        let with_generation = conn.query_sync(
            &format!(
                "{inventory_sql}, \
                 (SELECT generation_id FROM db_identity WHERE singleton = 0) AS generation_id"
            ),
            &[],
        );
        if with_generation.is_ok() {
            with_generation
        } else {
            conn.query_sync(inventory_sql, &[])
        }
    } else {
        conn.query_sync(inventory_sql, &[])
    };
    let rows = match inventory {
        Ok(rows) => rows,
        Err(error) => {
            return semantic_readiness_response(
                "fail",
                format!("failed to inspect sqlite inventory during health_check: {error}"),
            );
        }
    };
    let Some(row) = rows.first() else {
        return semantic_readiness_response(
            "fail",
            "sqlite inventory query returned no rows during health_check",
        );
    };
    let db_project_count = row
        .get_named::<i64>("project_count")
        .ok()
        .and_then(|count| u64::try_from(count).ok())
        .unwrap_or(0);
    let db_agent_count = row
        .get_named::<i64>("agent_count")
        .ok()
        .and_then(|count| u64::try_from(count).ok())
        .unwrap_or(0);
    let db_message_count = row
        .get_named::<i64>("message_count")
        .ok()
        .and_then(|count| u64::try_from(count).ok())
        .unwrap_or(0);
    let db_max_id = row.get_named::<i64>("max_id").unwrap_or(0);
    let archive_max_id = archive.latest_message_id.unwrap_or(0);
    let db_project_identities = match mcp_agent_mail_db::collect_db_project_identities(&conn) {
        Ok(identities) => identities,
        Err(error) => {
            return semantic_readiness_response(
                "fail",
                format!("failed to inspect sqlite project identities during health_check: {error}"),
            );
        }
    };
    let missing_archive_projects =
        mcp_agent_mail_db::archive_missing_project_identities(&archive, &db_project_identities);

    let archive_message_count = archive.unique_message_ids;
    let archive_messages_ahead =
        u64::try_from(archive_message_count).unwrap_or(u64::MAX) > db_message_count;
    let archive_latest_id_ahead = archive_max_id > db_max_id;
    let archive_metadata_ahead = mcp_agent_mail_db::pool::archive_metadata_advantage_is_decisive(
        archive.projects,
        archive.agents,
        archive_message_count,
        archive.latest_message_id,
        usize::try_from(db_project_count).unwrap_or(usize::MAX),
        usize::try_from(db_agent_count).unwrap_or(usize::MAX),
        usize::try_from(db_message_count).unwrap_or(usize::MAX),
        db_max_id,
        &missing_archive_projects,
    );

    if archive_messages_ahead || archive_latest_id_ahead || archive_metadata_ahead {
        let missing_project_suffix = if missing_archive_projects.is_empty() {
            String::new()
        } else {
            format!(
                ", missing archive project(s) in db: {}",
                missing_archive_projects.join(", ")
            )
        };
        return semantic_readiness_response(
            "fail",
            format!(
                "archive inventory is ahead of the sqlite index (archive projects={}, agents={}, messages={}, latest_id={}, db projects={}, agents={}, messages={}, max_id={}{})",
                archive.projects,
                archive.agents,
                archive.unique_message_ids,
                archive_max_id,
                db_project_count,
                db_agent_count,
                db_message_count,
                db_max_id,
                missing_project_suffix
            ),
        );
    }

    // br-kp1in.23: state the absolute gap. A DB far ahead of the archive is
    // either archive writes still queued (see queues.archive_lag) or writes
    // that never landed; it must not read as "aligned".
    let db_ahead_by =
        db_message_count.saturating_sub(u64::try_from(archive_message_count).unwrap_or(u64::MAX));
    let alignment = if db_ahead_by == 0 {
        "Archive and sqlite inventory are aligned".to_string()
    } else {
        format!(
            "sqlite is ahead of the archive by {db_ahead_by} message(s) (queued archive writes or \
             writes that never landed; compare queues.archive_lag)"
        )
    };
    let mut readiness = semantic_readiness_response(
        "ok",
        format!(
            "{alignment}: archive projects={}, agents={}, messages={}, db projects={}, agents={}, messages={}",
            archive.projects,
            archive.agents,
            archive.unique_message_ids,
            db_project_count,
            db_agent_count,
            db_message_count
        ),
    );
    readiness.archive_message_gap = Some(db_ahead_by);
    // Metadata-only checks discard ages across a restored inode even when a
    // backup retains the same logical token. No additional live DB is opened.
    #[cfg(unix)]
    if let Ok(token) = row.get_named::<String>("generation_id") {
        use std::os::unix::fs::MetadataExt as _;
        if let (Some(before), Ok(after)) = (source_identity_before, std::fs::metadata(&sqlite_path))
            && before.dev() == after.dev()
            && before.ino() == after.ino()
        {
            *observed_generation = Some(ArchiveGapProbe {
                generation: ArchiveGapGeneration {
                    token,
                    device: after.dev(),
                    inode: after.ino(),
                },
                observed_at,
            });
        }
    }
    // Other platforms keep the immediate warning without inventing a
    // persistence age until a source-bound physical identity is available.
    #[cfg(not(unix))]
    let _ = observed_at;
    readiness
}

/// Try to write an agent profile to the git archive. Failures are logged
/// but do not fail the tool call – the DB is the source of truth.
///
/// Uses the write-behind queue when available. If the queue is unavailable,
/// falls back to the direct storage path before giving up.
pub(crate) fn try_write_agent_profile(
    config: &Config,
    project_slug: &str,
    agent_json: &serde_json::Value,
) {
    let op = mcp_agent_mail_storage::WriteOp::AgentProfile {
        project_slug: project_slug.to_string(),
        config: config.clone(),
        agent_json: agent_json.clone(),
    };
    try_dispatch_archive_write(
        op,
        &format!("agent profile archive write project={project_slug}"),
    );
}

/// Serialize the durable, non-secret portion of an agent profile for the Git
/// archive.
///
/// Keeping lifecycle fields in the profile makes reconstruction preserve
/// routing state without ever archiving the registration token.
#[must_use]
pub fn agent_archive_profile_json(
    agent: &mcp_agent_mail_db::AgentRow,
    deregistered_at: Option<i64>,
) -> serde_json::Value {
    json!({
        "id": agent.id,
        "project_id": agent.project_id,
        "name": agent.name,
        "program": agent.program,
        "model": agent.model,
        "task_description": agent.task_description,
        "inception_ts": micros_to_iso(agent.inception_ts),
        "last_active_ts": micros_to_iso(agent.last_active_ts),
        "attachments_policy": agent.attachments_policy,
        "contact_policy": agent.contact_policy,
        "reaper_exempt": agent.reaper_exempt != 0,
        "retired_at": agent.retired_at.map(micros_to_iso),
        "deregistered_at": deregistered_at.map(micros_to_iso),
    })
}

/// The server owns a single DB, index and worker set. Routing just the
/// metadata write elsewhere would leave all subsequent mail in this DB.
pub(crate) fn require_project_mailbox(config: &Config, human_key: &str) -> McpResult<()> {
    if config.project_requires_isolation(Path::new(human_key)) {
        return Err(legacy_tool_error(
            "CONFIGURATION_ERROR",
            "Temporary project requires an isolated mailbox. Start a separate server from the project directory or set a private STORAGE_ROOT and DATABASE_URL together.",
            false,
            json!({"field": "human_key", "reason": "ephemeral_mailbox_required"}),
        ));
    }
    Ok(())
}

fn enqueue_project_semantic_index(project: &mcp_agent_mail_db::ProjectRow) {
    let project_id = project.id.unwrap_or(0);
    let _ = mcp_agent_mail_db::search_service::enqueue_semantic_document(
        mcp_agent_mail_db::search_planner::DocKind::Project,
        project_id,
        Some(project_id),
        &project.slug,
        &project.human_key,
    );
}

fn enqueue_agent_semantic_index(agent: &mcp_agent_mail_db::AgentRow) {
    let _ = mcp_agent_mail_db::search_service::enqueue_semantic_document(
        mcp_agent_mail_db::search_planner::DocKind::Agent,
        agent.id.unwrap_or(0),
        Some(agent.project_id),
        &agent.name,
        &format!(
            "{}\n{}\n{}",
            agent.program, agent.model, agent.task_description
        ),
    );
}

/// Health check response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthCheckResponse {
    pub status: String,
    pub health_level: String,
    pub environment: String,
    pub http_host: String,
    pub http_port: u16,
    pub database_url: String,
    /// Effective archive/storage root owned by this serving process.
    ///
    /// This is intentionally top-level (rather than only under the optional
    /// disk sample) so diagnostic clients can always bind their database and
    /// archive probes to the mailbox the daemon is actually serving.
    pub storage_root: String,
    /// How writes outside an explicit transaction run on this process's
    /// runtime connections (br-kp1in.16): `mvcc_concurrent`, `serialized`, or
    /// `not_observed` before the first pooled write connection opened.
    #[serde(default)]
    pub sqlite_autocommit_write_mode: String,
    /// MVCC and write-contention conflict/retry telemetry, including per-minute
    /// rolling rates (br-kp1in.16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mvcc_retries: Option<mcp_agent_mail_db::MvccRetryMetrics>,
    pub semantic_readiness: SemanticReadinessResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_utilization: Option<PoolUtilizationResponse>,
    /// Stage-level timeout evidence. This stays populated even when pool
    /// gauges are idle so a blocking-dispatch stall is never hidden behind an
    /// all-zero pool utilization report.
    pub timeout_diagnostics: TimeoutDiagnosticsResponse,
    /// Bounded live holders and unfinished waiters from the serving process.
    /// Missing/partial observations never certify the absence of blocked work.
    #[serde(default)]
    pub lock_activity: mcp_agent_mail_core::lock_order::LockActivitySnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queues: Option<QueuesHealthResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk: Option<DiskHealthResponse>,
    /// Retention/reclaim resident footprint (GH#210). An inapplicable or
    /// unavailable block is explained by the retention health contributor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention: Option<RetentionHealthResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrity: Option<IntegrityHealthResponse>,
    /// Read-only lexical index evidence from this daemon's admitted mailbox.
    /// Diagnostic clients must not open another pool to reconstruct this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lexical_backfill: Option<mcp_agent_mail_db::search_service::LexicalBackfillHealth>,
    /// Circuit state belongs to the serving process, not its diagnostic client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub circuit_breakers: Option<mcp_agent_mail_db::DbHealthStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic_indexing: Option<mcp_agent_mail_db::search_service::SemanticIndexingHealth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub two_tier_indexing: Option<mcp_agent_mail_db::search_service::TwoTierIndexingHealth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryStatusResponse>,
    /// Decomposed independent verdicts (br-bvq1x.3.1 / C1). The top-level
    /// `status`/`health_level` above is a strict roll-up that can never be
    /// greener than the weakest critical verdict here.
    pub verdicts: HealthVerdicts,
    /// Names of the verdicts that are not green, worst-first, so consumers can
    /// point directly at the failing subsystem.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing_verdicts: Vec<String>,
    /// Every input that can raise `health_level` beyond the verdict roll-up
    /// (GH#300): the roll-up itself, live pressure, archive materialization
    /// lag, commit-coalescer tail latency, and a deleted owning executable.
    /// A red `health_level` is always explained by one of these rows even
    /// when no decomposed verdict is red.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health_level_contributors: Vec<HealthLevelContributor>,
}

/// One input to the effective `health_level` (GH#300).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthLevelContributor {
    pub name: String,
    pub level: String,
    pub detail: String,
}

/// Descriptor pressure as a health level (br-kp1in.17): red at 90 % of the
/// soft `RLIMIT_NOFILE`, yellow at 70 % or while the open-descriptor floor
/// rises in every recent window (the leak signature).
const fn descriptor_health_level(
    utilization_pct: Option<u64>,
    floor_rising: bool,
) -> mcp_agent_mail_core::HealthLevel {
    use mcp_agent_mail_core::HealthLevel;
    match utilization_pct {
        Some(pct) if pct >= 90 => HealthLevel::Red,
        Some(pct) if pct >= 70 => HealthLevel::Yellow,
        _ if floor_rising => HealthLevel::Yellow,
        _ => HealthLevel::Green,
    }
}

fn descriptor_health_detail(
    descriptors: &mcp_agent_mail_core::FdMetricsSnapshot,
    growth: Option<&mcp_agent_mail_core::DescriptorFloorGrowth>,
) -> String {
    let open = descriptors
        .open_fds
        .map_or_else(|| "unknown".to_string(), |n| n.to_string());
    let soft = descriptors
        .soft_limit
        .map_or_else(|| "unlimited/unknown".to_string(), |n| n.to_string());
    let pct = descriptors
        .utilization_pct
        .map_or_else(String::new, |p| format!(" ({p}%)"));
    let floor = growth.map_or_else(
        || "no current descriptor floor growth estimate".to_string(),
        |growth| {
            let mut detail = format!(
                "floor rose in every window {:?} (+{}/h): possible descriptor leak",
                growth.floors, growth.per_hour
            );
            if let Some(seconds) =
                growth.projected_exhaustion_seconds(descriptors.open_fds, descriptors.soft_limit)
            {
                use std::fmt::Write as _;
                let _ = write!(
                    detail,
                    "; estimated soft-limit exhaustion in {seconds}s if observed growth continues"
                );
            }
            detail
        },
    );
    format!("{open} open of soft limit {soft}{pct}; {floor}")
}

/// Active recovery state surfaced in `health_check` when the mailbox is degraded or recovering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryStatusResponse {
    /// Current durability mode: "healthy", "`degraded_read_only`", "recovering", or "corrupt".
    pub mode: String,
    /// Mailbox ownership disposition: who holds the lock.
    pub owner: String,
    /// Next recommended operator action.
    pub next_action: String,
    /// Path to the most recent forensic bundle, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_path: Option<String>,
    /// Whether a recovery lock is currently held.
    pub recovery_lock_active: bool,
    /// PID of the process holding the recovery lock, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_lock_pid: Option<u32>,
    /// Whether the lock-owning process is running a deleted/replaced executable.
    ///
    /// GH#166: mail still flows through the stale process, but direct
    /// reservation/recovery paths refuse until a supervised restart.
    #[serde(default)]
    pub executable_deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityHealthResponse {
    pub last_ok_ts: i64,
    pub last_check_ts: i64,
    pub last_full_check_ts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_check_kind: Option<mcp_agent_mail_db::CheckKind>,
    pub last_check_outcome: mcp_agent_mail_db::IntegrityCheckOutcome,
    pub last_full_check_outcome: mcp_agent_mail_db::IntegrityCheckOutcome,
    pub checks_total: u64,
    pub failures_total: u64,
    /// Current failures, separate from the lifetime tally.
    pub failures_since_last_ok: u64,
    /// Accepted never-written orphan pages, retained as a space advisory.
    pub never_written_orphan_pages: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskHealthResponse {
    pub storage_root: String,
    pub storage_probe_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_probe_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_free_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_free_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_free_bytes: Option<u64>,
    pub pressure: String,
    pub archive_writes_disabled: bool,
    pub warning_threshold_mb: u64,
    pub critical_threshold_mb: u64,
    pub fatal_threshold_mb: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// Retention/reclaim footprint surfaced through `health_check` (GH#210).
///
/// A never-delete forensic policy is only safe when somebody is told: the
/// 22 GB-vs-1.6 MB incident sat invisible for a month because the resident
/// backup/forensic bytes had no health surface. The accounting is the same
/// single implementation `am doctor health` uses
/// ([`mcp_agent_mail_db::recovery_retention::retention_resident_stats`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionHealthResponse {
    /// Total resident logical bytes: recovery debris + de-duplicated direct
    /// backups + move-only reclaim staging + parent-wide proactive stages.
    pub resident_bytes: u64,
    /// Resident bytes per category label (only nonzero categories present):
    /// `forensic_bundle`, `corrupt_quarantine`, `archive_reconcile_backup`,
    /// `sidecar_snapshot`, `stale_artifact`, `direct_backup`,
    /// `reclaimable_staging`, `proactive_backup_staging`. Proactive stages may
    /// belong to another mailbox sharing the database parent; this is a disk
    /// footprint, not proof of ownership or permission to reclaim them.
    pub resident_bytes_by_category: std::collections::BTreeMap<String, u64>,
    /// Bytes already consolidated into `doctor/reclaimable/` awaiting an
    /// explicit operator removal.
    pub reclaimable_staging_bytes: u64,
    /// Bytes the configured retention policy would consolidate right now.
    pub reclaimable_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_database_bytes: Option<u64>,
    /// True when `reclaimable_bytes` crosses the operator alert threshold
    /// (`doctor_retention_alert_bytes`) — the same threshold the integrity
    /// guard's observe-and-alert sweep warns on. Next step: `am doctor reclaim`.
    pub reclaimable_attention: bool,
    /// Resident evidence exceeds both the absolute floor and 20x live DB
    /// size (absolute floor only when live size is unknown). This includes
    /// protected backups and stage copies; it is not reclamation authority.
    #[serde(default)]
    pub resident_attention: bool,
    /// The same count and projected-byte policy the automatic exporter uses.
    /// An observed refusal degrades health even when byte alerts are disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_backup_staging: Option<BackupStagingHealthResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupStagingHealthResponse {
    pub retained_artifacts: usize,
    pub retained_bytes: u64,
    pub projected_bytes: u64,
    pub artifact_limit: usize,
    pub byte_limit: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
}

impl BackupStagingHealthResponse {
    fn from_assessment(
        assessment: mcp_agent_mail_db::recovery_retention::staging::AutomaticBackupStagingAssessment,
    ) -> Self {
        Self {
            retained_artifacts: assessment.inventory.artifacts(),
            retained_bytes: assessment.inventory.bytes,
            projected_bytes: assessment.projected_bytes,
            artifact_limit: mcp_agent_mail_db::recovery_retention::staging::MAX_RETAINED_STAGES,
            byte_limit: assessment.byte_limit,
            refusal: assessment
                .check_budget()
                .err()
                .map(|error| error.to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolUtilizationResponse {
    #[serde(default)]
    pub pool_count: u64,
    #[serde(default)]
    pub max_connections: u64,
    pub active: u64,
    pub idle: u64,
    pub total: u64,
    pub pending: u64,
    pub peak_active: u64,
    /// Highest active/configured-capacity percentage among observed pools.
    pub utilization_pct: u64,
    #[serde(default)]
    pub last_sample_us: u64,
    #[serde(default)]
    pub sample_stale: bool,
    pub acquire_p50_ms: u64,
    pub acquire_p95_ms: u64,
    pub acquire_p99_ms: u64,
    pub over_80_for_s: u64,
    pub warning: bool,
}

/// Timeout evidence shared with the HTTP dispatch timeout error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeoutDiagnosticsResponse {
    /// The ecosystem request deadline used for stage attribution.
    pub client_deadline_ms: u64,
    /// Coalescer p99 threshold that prevents a green health result.
    pub coalescer_degraded_p99_bound_ms: u64,
    /// The measured bottleneck, or an explicit unattributed dispatch state.
    pub contended_path: String,
    /// True only when the named measured stage reached the client deadline.
    pub stage_exceeded_client_deadline: bool,
    /// Width of the trailing window the p99 evidence below covers. These are
    /// recent percentiles, not process-lifetime ones (GH#245).
    pub p99_window_secs: u64,
    pub pool_acquire_p99_ms: u64,
    pub database_write_p99_ms: u64,
    /// Off the request path since ack-fast: archive lag cannot time a tool out.
    pub archive_wbq_p99_ms: u64,
    /// Enqueue-to-durable latency of the archive commit QUEUE — not pure git
    /// work, and off the request path since ack-fast (GH#245).
    pub archive_commit_queue_p99_ms: u64,
    /// Pure git commit latency, so queue latency is never mistaken for git
    /// being slow (GH#245).
    pub git_commit_p99_ms: u64,
    /// Non-pool occupancy from the blocking dispatch handoff.
    pub blocking_dispatch_inflight: u64,
    pub blocking_dispatch_zombies: u64,
    pub blocking_dispatch_timeouts_total: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuesHealthResponse {
    pub wbq: WbqQueueHealthResponse,
    pub commit_coalescer: CommitCoalescerHealthResponse,
    /// Archive-materialization lag: how far the git archive trails the
    /// authoritative DB (br-ack-fast-storage-commit-reply-3ac88).
    pub archive_lag: ArchiveLagHealthResponse,
}

/// Live archive-materialization lag surfaced through `health_check`.
///
/// The tool reply is decoupled from git-archive materialization (ack-fast), so
/// this metric is how operators observe the eventual-consistency window: the age
/// of the oldest write that is durable in the DB but not yet in the archive, plus
/// the depth of the durable retry backlog and commit coalescer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveLagHealthResponse {
    /// Queue mutex that could not be sampled; null means the sample is complete.
    pub unavailable_lock: Option<String>,
    /// Ops in the durable retry backlog (WBQ-unavailable fallback path).
    pub backlog_depth: Option<u64>,
    /// Age of the oldest op in the retry backlog, milliseconds.
    pub backlog_oldest_age_ms: Option<u64>,
    /// Enqueued-but-not-committed requests in the commit coalescer.
    pub coalescer_pending: u64,
    /// Age of the oldest uncommitted coalescer request, milliseconds.
    pub coalescer_oldest_age_ms: Option<u64>,
    /// Longest interval without a committed request among repositories with
    /// queued or in-flight coalescer work, milliseconds.
    #[serde(default)]
    pub coalescer_since_progress_ms: Option<u64>,
    /// Age of the oldest unmaterialized archive write overall, milliseconds.
    pub oldest_unmaterialized_ms: Option<u64>,
    /// Lifetime totals for the retry backlog.
    pub backlog_enqueued_total: u64,
    pub backlog_drained_total: u64,
    /// Ops dropped because the retry backlog was full (DB stays authoritative).
    pub backlog_dropped_total: u64,
    /// Ops enqueued WITHOUT a durable journal (local-disk journal write failed):
    /// not crash-safe until drained. Nonzero sets this subsystem's `warning`
    /// flag so a disk that cannot journal is never silently green (br-ack-fast).
    pub backlog_ephemeral_total: u64,
    /// Configured warn/critical bounds (ms) for the oldest-unmaterialized age.
    pub warn_threshold_ms: u64,
    pub critical_threshold_ms: u64,
    /// True when the oldest-unmaterialized age is at/over the warn bound.
    pub warning: bool,
    /// Ops waiting in the write-behind queue channel (br-kp1in.23).
    #[serde(default)]
    pub wbq_depth: u64,
    /// Age of the oldest op in the batch the WBQ drain is executing, ms.
    #[serde(default)]
    pub wbq_inflight_oldest_age_ms: u64,
    /// How long the WBQ drain has been executing its current batch, ms.
    #[serde(default)]
    pub wbq_inflight_execution_ms: u64,
    /// How long queued WBQ work has waited without a completed op, ms.
    #[serde(default)]
    pub wbq_since_progress_ms: u64,
    /// True when one WBQ batch has been executing past the critical bound, or
    /// pending WBQ/coalescer work has seen no completed op for that long: the
    /// drain is stuck, not merely behind.
    #[serde(default)]
    pub drain_stalled: bool,
}

impl ArchiveLagHealthResponse {
    fn from_sample(
        lag: &mcp_agent_mail_storage::ArchiveLagSnapshot,
        unavailable_lock: Option<&str>,
        warn_us: u64,
        critical_us: u64,
    ) -> Self {
        let complete = unavailable_lock.is_none();
        Self {
            unavailable_lock: unavailable_lock.map(str::to_string),
            backlog_depth: complete.then_some(lag.backlog_depth),
            backlog_oldest_age_ms: complete.then(|| us_to_ms_ceil(lag.backlog_oldest_age_us)),
            coalescer_pending: lag.coalescer_pending,
            coalescer_oldest_age_ms: complete.then(|| us_to_ms_ceil(lag.coalescer_oldest_age_us)),
            coalescer_since_progress_ms: complete
                .then(|| us_to_ms_ceil(lag.coalescer_since_progress_us)),
            oldest_unmaterialized_ms: complete.then(|| us_to_ms_ceil(lag.oldest_unmaterialized_us)),
            backlog_enqueued_total: lag.enqueued_total,
            backlog_drained_total: lag.drained_total,
            backlog_dropped_total: lag.dropped_total,
            backlog_ephemeral_total: lag.ephemeral_total,
            warn_threshold_ms: warn_us.div_ceil(1_000),
            critical_threshold_ms: critical_us.div_ceil(1_000),
            warning: !complete
                || lag.oldest_unmaterialized_us >= warn_us
                || lag.ephemeral_total > 0,
            wbq_depth: lag.wbq_depth,
            wbq_inflight_oldest_age_ms: us_to_ms_ceil(lag.wbq_inflight_oldest_age_us),
            wbq_inflight_execution_ms: us_to_ms_ceil(lag.wbq_inflight_execution_us),
            wbq_since_progress_ms: us_to_ms_ceil(lag.wbq_since_progress_us),
            drain_stalled: archive_drain_stall_detail(lag, critical_us).is_some(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WbqQueueHealthResponse {
    pub depth: u64,
    pub capacity: u64,
    pub utilization_pct: u64,
    pub peak_depth: u64,
    pub enqueued_total: u64,
    pub drained_total: u64,
    pub errors_total: u64,
    pub backpressure_total: u64,
    pub latency_p50_ms: u64,
    pub latency_p95_ms: u64,
    pub latency_p99_ms: u64,
    pub over_80_for_s: u64,
    pub warning: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitCoalescerHealthResponse {
    pub pending_requests: u64,
    pub soft_cap: u64,
    pub utilization_pct: u64,
    pub peak_pending_requests: u64,
    pub enqueued_total: u64,
    pub drained_total: u64,
    pub errors_total: u64,
    /// Requests this process transferred to durable archive repair records.
    /// The journal persists across restarts and can include older requests.
    #[serde(default)]
    pub retired_requests_total: u64,
    /// Retained repair filenames for this archive, including earlier runs.
    /// Older servers may omit this observation. Never add it to retirements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_inventory: Option<mcp_agent_mail_storage::CommitRepairInventory>,
    pub sync_fallbacks_total: u64,
    /// Process-lifetime queue latency summary.
    pub latency_p50_ms: u64,
    pub latency_p95_ms: u64,
    pub latency_p99_ms: u64,
    /// Configured p99 bound below the 30-second client deadline.
    pub degraded_p99_bound_ms: u64,
    /// True when recent p99 has reached the configured functional-degradation bound.
    pub functionally_degraded: bool,
    pub over_80_for_s: u64,
    pub warning: bool,
}

/// Project response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectResponse {
    pub id: i64,
    pub slug: String,
    pub human_key: String,
    pub created_at: String,
}

/// Project response with worktree identity metadata (when `WORKTREES_ENABLED=1`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectWithIdentityResponse {
    pub id: i64,
    pub created_at: String,
    #[serde(flatten)]
    pub identity: mcp_agent_mail_core::ProjectIdentity,
}

/// Default capabilities granted to every registered agent regardless of
/// transport or auth method (Bearer token, JWT, or unauthenticated local).
pub const DEFAULT_AGENT_CAPABILITIES: &[&str] = &[
    "send_message",
    "fetch_inbox",
    "file_reservation_paths",
    "acknowledge_message",
];

/// Agent response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResponse {
    pub id: i64,
    pub name: String,
    pub program: String,
    pub model: String,
    pub task_description: String,
    pub inception_ts: String,
    pub last_active_ts: String,
    pub project_id: i64,
    pub attachments_policy: String,
    #[serde(default)]
    pub reaper_exempt: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Registration token for sender identity verification.
    /// Returned only on registration; callers must store it and present it as
    /// `sender_token` when sending messages to prove ownership of this agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_token: Option<String>,
    /// Explicit opt-out survives nested macro responses. Absent by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_token_returned: Option<bool>,
    /// Retirement timestamp, when the identity is temporarily inactive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_at: Option<String>,
    /// Deregistration timestamp, when the identity is permanently inactive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deregistered_at: Option<String>,
}

/// Why a lifecycle call was refused (`AUTHENTICATION_REQUIRED` details).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleAuthRefusal {
    /// A non-empty `registration_token` was supplied and does not match.
    TokenMismatch,
    /// No token; the policy accepts a bound pane but none resolved to the agent.
    NoBoundPane,
    /// No token; the policy does not accept a bound pane on this transport.
    TokenRequired,
}

impl LifecycleAuthRefusal {
    const fn as_str(self) -> &'static str {
        match self {
            Self::TokenMismatch => "token_mismatch",
            Self::NoBoundPane => "no_bound_pane",
            Self::TokenRequired => "token_required",
        }
    }
}

/// The transport-neutral lifecycle authorization decision.
///
/// `pane_bound_to_agent` is only consulted when the policy accepts a bound
/// pane *and* no token was supplied, so an HTTP call without a token never
/// spawns a tmux probe, and an explicitly supplied but invalid token never
/// falls back to ambient pane identity (stale or stolen credentials stay
/// loud).
fn lifecycle_auth_decision(
    policy: mcp_agent_mail_core::LifecycleAuthPolicy,
    provided_token: Option<&str>,
    stored_token: Option<&str>,
    pane_bound_to_agent: impl FnOnce() -> bool,
) -> Result<(), LifecycleAuthRefusal> {
    let provided_token = provided_token.filter(|token| !token.is_empty());
    if let Some(provided) = provided_token {
        return if stored_token.is_some_and(|stored| {
            mcp_agent_mail_core::setup::constant_time_str_eq(provided, stored)
        }) {
            Ok(())
        } else {
            Err(LifecycleAuthRefusal::TokenMismatch)
        };
    }
    if !policy.accepts_bound_pane() {
        return Err(LifecycleAuthRefusal::TokenRequired);
    }
    if pane_bound_to_agent() {
        Ok(())
    } else {
        Err(LifecycleAuthRefusal::NoBoundPane)
    }
}

/// Authorize a lifecycle transition (`retire_agent`, `unretire_agent`,
/// `deregister_agent`) for `agent` under the policy of `transport`.
///
/// See [`mcp_agent_mail_core::LifecycleAuthPolicy`]: over stdio a tmux pane
/// bound to the agent may stand in for the registration token; over HTTP
/// (`am serve-http`) the pane context is a client assertion and only the
/// token authorizes.
fn authenticate_lifecycle_agent<'a>(
    project: &mcp_agent_mail_db::ProjectRow,
    agent: &'a mcp_agent_mail_db::AgentRow,
    registration_token: Option<&'a str>,
    pane_id: Option<&str>,
    tmux_server: mcp_agent_mail_core::TmuxServer<'_>,
    transport: mcp_agent_mail_core::CallTransport,
    action: &str,
) -> McpResult<Option<mcp_agent_mail_db::queries::AgentCredentialProof<'a>>> {
    let policy = mcp_agent_mail_core::LifecycleAuthPolicy::for_transport(transport);
    let Err(refusal) = lifecycle_auth_decision(
        policy,
        registration_token,
        agent.registration_token.as_deref(),
        || {
            mcp_agent_mail_core::resolve_identity_with_optional_pane_on_server(
                &project.human_key,
                pane_id,
                tmux_server,
            )
            .is_some_and(|resolved| resolved.eq_ignore_ascii_case(&agent.name))
        },
    ) else {
        // Keep the presented credential alive through the database transaction.
        // A successful preflight cannot authorize a later write after rotation.
        return Ok(registration_token
            .filter(|token| !token.is_empty())
            .map(|token| mcp_agent_mail_db::queries::AgentCredentialProof {
                project_id: agent.project_id,
                agent_name: &agent.name,
                registration_token: token,
            }));
    };
    Err(lifecycle_auth_error(
        project, agent, transport, action, refusal,
    ))
}

fn lifecycle_auth_error(
    project: &mcp_agent_mail_db::ProjectRow,
    agent: &mcp_agent_mail_db::AgentRow,
    transport: mcp_agent_mail_core::CallTransport,
    action: &str,
    refusal: LifecycleAuthRefusal,
) -> McpError {
    let policy = mcp_agent_mail_core::LifecycleAuthPolicy::for_transport(transport);
    let name = &agent.name;
    let message = match refusal {
        LifecycleAuthRefusal::TokenMismatch => format!(
            "{action} was refused: the supplied registration_token does not match agent '{name}'. \
Present the token returned when '{name}' was registered (the `registration_token` field of the \
register_agent / create_agent_identity / macro_start_session response)."
        ),
        LifecycleAuthRefusal::TokenRequired => format!(
            "{action} over HTTP requires the registration_token for agent '{name}'; a tmux pane bound \
to the agent does not authorize lifecycle changes on this transport. Present the token returned when \
'{name}' was registered (the `registration_token` field of the register_agent / create_agent_identity / \
macro_start_session response). Over stdio the same call may instead run from the pane bound to '{name}'."
        ),
        LifecycleAuthRefusal::NoBoundPane => format!(
            "{action} requires the registration_token for agent '{name}', or a tmux pane session bound to \
that agent. Present the token returned when '{name}' was registered (the `registration_token` field of \
the register_agent / create_agent_identity / macro_start_session response), or run the call from \
the pane '{name}' registered in."
        ),
    };

    legacy_tool_error(
        "AUTHENTICATION_REQUIRED",
        message,
        true,
        json!({
            "agent_name": agent.name,
            "project_key": project.human_key,
            "token_param": "registration_token",
            "token_source": "register_agent / create_agent_identity / macro_start_session response field `registration_token`",
            "transport": transport.as_str(),
            "policy": policy.as_str(),
            "reason": refusal.as_str(),
        }),
    )
}

fn lifecycle_mutation_result(
    result: Outcome<mcp_agent_mail_db::AgentRow, mcp_agent_mail_db::DbError>,
    project: &mcp_agent_mail_db::ProjectRow,
    agent: &mcp_agent_mail_db::AgentRow,
    transport: mcp_agent_mail_core::CallTransport,
    action: &str,
) -> McpResult<mcp_agent_mail_db::AgentRow> {
    match result {
        Outcome::Err(mcp_agent_mail_db::DbError::InvalidArgument {
            field: "agent_credential_mismatch" | "agent_credential_unavailable",
            ..
        }) => Err(lifecycle_auth_error(
            project,
            agent,
            transport,
            action,
            LifecycleAuthRefusal::TokenMismatch,
        )),
        other => db_outcome_to_mcp_result(other),
    }
}

/// Validate a tool's `call_transport` argument into a
/// [`mcp_agent_mail_core::CallTransport`]. `None`/blank means stdio (the only
/// transport on which the argument is ever absent: the HTTP daemon always
/// stamps it); a present-but-unknown value is a caller error, never a silent
/// downgrade to the more permissive stdio policy.
pub(crate) fn validated_call_transport(
    raw: Option<&str>,
) -> McpResult<mcp_agent_mail_core::CallTransport> {
    let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(mcp_agent_mail_core::CallTransport::Stdio);
    };
    mcp_agent_mail_core::CallTransport::parse(raw).map_err(|error| {
        legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Invalid argument value: {error}, got: '{raw}'. \
Omit call_transport over stdio; the HTTP daemon fills it in itself. \
Check that all parameters have valid values."
            ),
            true,
            json!({
                "field": mcp_agent_mail_core::CallTransport::ARG_NAME,
                "allowed": ["stdio", "http"],
            }),
        )
    })
}

/// Validate a tool's `tmux_socket_path` argument (GH#310) into an owned,
/// normalized path. `None`/blank means "ambient server" (the legacy behavior);
/// a present-but-malformed value is a caller error, never a silent downgrade.
pub(crate) fn validated_tmux_socket_path(raw: Option<&str>) -> McpResult<Option<String>> {
    let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    mcp_agent_mail_core::validate_tmux_socket_path(raw)
        .map(Some)
        .map_err(|error| {
            legacy_tool_error(
                "INVALID_TMUX_SOCKET_PATH",
                format!("tmux_socket_path is invalid: {error}"),
                true,
                json!({ "field": "tmux_socket_path" }),
            )
        })
}

async fn reject_deregistered_lifecycle_transition(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    agent: &mcp_agent_mail_db::AgentRow,
    action: &str,
) -> McpResult<()> {
    let agent_id = agent
        .id
        .ok_or_else(|| McpError::internal_error("Agent row missing id"))?;
    let deregistered_at = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent_deregistered_at(ctx.cx(), pool, agent_id).await,
    )?;
    let Some(deregistered_at) = deregistered_at else {
        return Ok(());
    };

    Err(legacy_tool_error(
        "AGENT_DEREGISTERED",
        format!(
            "Agent '{}' was deregistered and cannot be {action}; create a new identity instead.",
            agent.name
        ),
        false,
        json!({
            "agent_name": agent.name,
            "state": "deregistered",
            "action": action,
            "deregistered_at": micros_to_iso(deregistered_at),
        }),
    ))
}

/// Whois response with optional recent commits
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoisResponse {
    #[serde(flatten)]
    pub agent: AgentResponse,
    pub recent_commits: Vec<CommitInfo>,
    /// Present when history enrichment exhausted its budget; older matching
    /// commits may exist even if the returned list is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_commits_truncated: Option<bool>,
}

/// Git commit information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitInfo {
    pub hexsha: String,
    pub summary: String,
    pub authored_ts: String,
}

/// Check infrastructure health and return configuration status.
///
/// Returns basic server configuration and status information.
///
/// # Conformance
/// Python-parity.
#[tool(description = "Return basic readiness information for the Agent Mail server.")]
#[allow(clippy::too_many_lines)]
pub fn health_check(_ctx: &McpContext) -> McpResult<String> {
    let config = &Config::get();
    let mut observed_generation = None;
    let mut semantic_readiness = health_check_semantic_readiness(config, &mut observed_generation);
    let pool = if semantic_readiness.status == "fail" {
        None
    } else {
        match get_authoritative_live_db_pool() {
            Ok(pool) => Some(pool),
            Err(error) => {
                semantic_readiness = semantic_readiness_response(
                    "fail",
                    format!("database pool bootstrap failed during health_check: {error}"),
                );
                None
            }
        }
    };
    // Storage startup and write callers own worker lifecycle. A health probe
    // must not wait behind shutdown/restart admission or restart those workers.
    let disk_sample = if config.disk_space_monitor_enabled {
        Some(mcp_agent_mail_core::disk::sample_and_record(config))
    } else {
        None
    };
    // Include the disk sample in the same observation used for pressure
    // classification, reported queue gauges, and the pressure explanation.
    let metrics = mcp_agent_mail_core::global_metrics().snapshot();
    let timeout_diagnostics = mcp_agent_mail_core::metrics::timeout_diagnostics_snapshot(
        mcp_agent_mail_core::config::ECOSYSTEM_CLIENT_DEADLINE_MS.saturating_mul(1_000),
    );
    let coalescer_latency_level = coalescer_latency_health_level(
        &metrics.storage,
        config.health_commit_coalescer_p99_degraded_ms,
    );
    let recent_coalescer_latency = &metrics.storage.commit_queue_latency_recent_us;
    let repair_inventory = mcp_agent_mail_storage::commit_repair_inventory(&config.storage_root);
    let repair_warning = repair_inventory.warning_detail();
    let coalescer_retirement_level =
        if metrics.storage.commit_retired_requests_total > 0 || repair_warning.is_some() {
            mcp_agent_mail_core::HealthLevel::Yellow
        } else {
            mcp_agent_mail_core::HealthLevel::Green
        };
    // Match the resource census and core health classifier's wall clock. The
    // monotonic message-timestamp allocator intentionally clamps clock skew.
    let now_us = u64::try_from(mcp_agent_mail_db::now_micros_raw()).unwrap_or(0);

    // Ack-fast archive-materialization lag (br-ack-fast-storage-commit-reply-3ac88):
    // tool replies are decoupled from git-archive materialization, so this is the
    // eventual-consistency window operators watch. Bounds degrade health_level so a
    // stuck archive can never read fully green (acceptance criterion (b)).
    let (archive_lag, unavailable_archive_lock) =
        match mcp_agent_mail_storage::try_archive_lag_snapshot() {
            Ok(sample) => (sample, None),
            Err(unavailable) => (unavailable.lower_bound, Some(unavailable.unavailable_lock)),
        };
    let archive_lag_warn_us = mcp_agent_mail_storage::archive_lag_warn_threshold_us();
    let archive_lag_critical_us = mcp_agent_mail_storage::archive_lag_critical_threshold_us();
    let archive_lag_oldest_us = archive_lag.oldest_unmaterialized_us;
    // br-kp1in.23: one batch executing past the critical bound, or queued work
    // with no completed op for that long (e.g. a dead drain thread), means the
    // drain is blocked (observed 2026-09-23: zero progress while thousands queued).
    let archive_drain_stall = archive_drain_stall_detail(&archive_lag, archive_lag_critical_us);
    let archive_drain_stalled = archive_drain_stall.is_some();

    // br-kp1in.44: an idle pool must not hide memory-driven red. Classify,
    // cache and explain one observation rather than taking another snapshot.
    let pressure_signals = mcp_agent_mail_core::HealthSignals::from_snapshot(&metrics, now_us);
    let over_80_for_s = pressure_signals.pool_over_80_for_s;
    let (pressure_level, _changed) =
        mcp_agent_mail_core::backpressure::refresh_health_level_from_snapshot(&metrics, now_us);

    // C1 (br-bvq1x.3.1): decompose health into independent verdicts and roll up
    // strictly, so a green top-level can never coexist with a broken critical
    // subsystem (db/write/transport).
    let recovery = build_recovery_status(config);
    let integrity_metrics = mcp_agent_mail_db::integrity_metrics();
    // Unknown queues cannot prove an idle gap. Pause its age and retain the
    // last confirmed failure rather than treating an unavailable sample as
    // evidence of either new persistence or recovery.
    let queue_unknown = unavailable_archive_lock.is_some();
    let archive_pending = archive_writes_pending(&archive_lag);
    let idle_gap_age = observe_idle_archive_gap(
        config,
        observed_generation.as_ref(),
        &semantic_readiness,
        (!queue_unknown).then_some(archive_pending),
    );
    let mut verdicts = compute_health_verdicts(
        config,
        pool.is_some(),
        &semantic_readiness,
        &integrity_metrics,
        archive_drain_stall.as_deref(),
        archive_pending || queue_unknown,
    );
    apply_idle_archive_gap_health(
        &mut semantic_readiness,
        &mut verdicts,
        archive_pending || queue_unknown,
        idle_gap_age,
    );
    if let Some(lock) = unavailable_archive_lock {
        apply_archive_sample_unavailable(&mut verdicts, lock, idle_gap_age);
    }
    let lock_activity = mcp_agent_mail_core::lock_order::lock_activity_snapshot();
    let lock_wait_verdict = lock_wait_health_verdict(&lock_activity);
    let critical_red = verdicts.rollup_level() == mcp_agent_mail_core::HealthLevel::Red
        || lock_wait_verdict.level() == mcp_agent_mail_core::HealthLevel::Red;
    // The top-level level can never be greener than the weakest critical
    // verdict (or the live pressure level).
    let mut effective_level = pressure_level
        .max(verdicts.rollup_level())
        .max(lock_wait_verdict.level());
    // GH#166: a deleted/replaced executable owning the mailbox locks blocks direct
    // reservation/recovery paths even while mail still flows through the stale
    // process. Never report fully green readiness in that state (status stays
    // "ok" — it is degraded, not down — but health_level drops to at least yellow).
    if recovery.as_ref().is_some_and(|r| r.executable_deleted) {
        effective_level = effective_level.max(mcp_agent_mail_core::HealthLevel::Yellow);
    }
    // Archive lag past the configured bounds degrades readiness (never green)
    // without flipping the top-level `status` to "error": a lagging archive is
    // eventual-consistency degradation, not a down critical subsystem. A
    // stalled drain is not converging and is already red in archive_db_parity.
    if archive_lag_oldest_us >= archive_lag_critical_us {
        effective_level = effective_level.max(mcp_agent_mail_core::HealthLevel::Red);
    } else if unavailable_archive_lock.is_some() || archive_lag_oldest_us >= archive_lag_warn_us {
        effective_level = effective_level.max(mcp_agent_mail_core::HealthLevel::Yellow);
    }
    // A coalescer can have an empty queue now while its tail latency is already
    // consuming most of the fixed ecosystem client deadline. Treat that as
    // functional degradation so an all-zero pool snapshot cannot hide it.
    effective_level = effective_level.max(coalescer_latency_level);
    // A drained active queue does not prove every request reached Git: poison
    // requests can be retired to let healthy work progress. Keep this visible
    // without tripping the WBQ write-admission latch or blocking new writes.
    effective_level = effective_level.max(coalescer_retirement_level);
    // Every send is refused while a lost archive write is unverified. Mail that
    // cannot be sent is not a healthy mail server (br-x6ufn).
    let mail_refused = mcp_agent_mail_storage::durability_degraded();
    if mail_refused {
        effective_level = mcp_agent_mail_core::HealthLevel::Red;
    }
    // The process runs, but its mailbox did not start: `/health` is 503 and
    // writes are refused for this reason (br-h3h7k).
    let start_failure =
        mcp_agent_mail_db::get_cached_pool(&mcp_agent_mail_db::DbPoolConfig::from_config(config))
            .and_then(|pool| pool.initialization_failure());
    if start_failure.is_some() {
        effective_level = mcp_agent_mail_core::HealthLevel::Red;
    }
    // br-kp1in.17: descriptor exhaustion is what took v0.3.36 daemons down;
    // name the headroom and a rising descriptor floor before it bites.
    let descriptors = mcp_agent_mail_core::fd_metrics_snapshot();
    let descriptor_growth = mcp_agent_mail_core::descriptor_floor_growth();
    let descriptor_level =
        descriptor_health_level(descriptors.utilization_pct, descriptor_growth.is_some());
    effective_level = effective_level.max(descriptor_level);
    // Observe retention once: the payload and roll-up must use the same
    // inventory. Missing evidence or excessive retained bytes is yellow,
    // never a reason to clear a stronger verdict or trip the DB breaker.
    let retention = health_check_retention_block(config);
    let retention_verdict = retention_health_verdict(&retention);
    effective_level = effective_level.max(retention_verdict.level());
    let message_files = message_files_health(&config.storage_root);
    if let Some(verdict) = &message_files {
        effective_level = effective_level.max(verdict.level());
    }
    let failing_verdicts = verdicts.failing_names();
    // GH#300: name every input behind the effective level so a red or yellow
    // top level that no decomposed verdict explains (live pressure, archive
    // lag, coalescer tail) is visible in the payload instead of looking like
    // nondeterministic aggregation.
    let archive_lag_level = if archive_lag_oldest_us >= archive_lag_critical_us {
        mcp_agent_mail_core::HealthLevel::Red
    } else if unavailable_archive_lock.is_some() || archive_lag_oldest_us >= archive_lag_warn_us {
        mcp_agent_mail_core::HealthLevel::Yellow
    } else {
        mcp_agent_mail_core::HealthLevel::Green
    };
    let mut health_level_contributors = vec![
        HealthLevelContributor {
            name: "verdicts".to_string(),
            level: verdicts.rollup_level().to_string(),
            detail: if failing_verdicts.is_empty() {
                "all critical verdicts green".to_string()
            } else {
                format!("not green: {}", failing_verdicts.join(", "))
            },
        },
        HealthLevelContributor {
            name: "pressure".to_string(),
            level: pressure_level.to_string(),
            detail: pressure_signals.pressure_detail(&metrics.system, config),
        },
        HealthLevelContributor {
            name: "archive_lag".to_string(),
            level: archive_lag_level.to_string(),
            detail: format!(
                "{}confirmed lag lower bound: {} ms (warn {} ms, critical {} ms); \
                 wbq depth {}, in-flight batch executing {} ms, no completed op for {} ms; \
                 coalescer pending {}, confirmed progress-gap lower bound {} ms{}",
                unavailable_archive_lock.map_or_else(String::new, |lock| {
                    format!("archive sample unavailable at {lock}; ")
                }),
                archive_lag_oldest_us / 1_000,
                archive_lag_warn_us / 1_000,
                archive_lag_critical_us / 1_000,
                archive_lag.wbq_depth,
                archive_lag.wbq_inflight_execution_us / 1_000,
                archive_lag.wbq_since_progress_us / 1_000,
                archive_lag.coalescer_pending,
                archive_lag.coalescer_since_progress_us / 1_000,
                if archive_drain_stalled {
                    " — DRAIN STALLED"
                } else {
                    ""
                }
            ),
        },
        HealthLevelContributor {
            name: "coalescer_latency".to_string(),
            level: coalescer_latency_level.to_string(),
            detail: if recent_coalescer_latency.count == 0 {
                "no recent commit coalescer latency samples".to_string()
            } else {
                format!(
                    "recent commit coalescer p99 {} ms (degraded at {} ms, red at {} ms, {} samples)",
                    recent_coalescer_latency.p99 / 1_000,
                    config.health_commit_coalescer_p99_degraded_ms,
                    mcp_agent_mail_core::config::ECOSYSTEM_CLIENT_DEADLINE_MS,
                    recent_coalescer_latency.count,
                )
            },
        },
        HealthLevelContributor {
            name: "coalescer_retirements".to_string(),
            level: coalescer_retirement_level.to_string(),
            detail: match (metrics.storage.commit_retired_requests_total, repair_warning) {
                (0, None) => "no commit requests parked in this process or repair files found".into(),
                (0, Some(warning)) => warning,
                (count, warning) => format!(
                    "{count} commit requests parked in this process without a confirmed Git commit. {}",
                    warning.as_deref().unwrap_or(
                        "Use git rev-parse --git-path agent-mail-commit-repair in the affected archive to locate repair records."
                    )
                ),
            },
        },
        HealthLevelContributor {
            name: "descriptors".to_string(),
            level: descriptor_level.to_string(),
            detail: descriptor_health_detail(&descriptors, descriptor_growth.as_ref()),
        },
        HealthLevelContributor {
            name: "retention".to_string(),
            level: retention_verdict.status,
            detail: retention_verdict.detail,
        },
        HealthLevelContributor {
            name: "lock_waits".to_string(),
            level: lock_wait_verdict.status,
            detail: lock_wait_verdict.detail,
        },
    ];
    if recovery.as_ref().is_some_and(|r| r.executable_deleted) {
        health_level_contributors.push(HealthLevelContributor {
            name: "executable_deleted".to_string(),
            level: mcp_agent_mail_core::HealthLevel::Yellow.to_string(),
            detail: "the executable owning the mailbox locks was deleted or replaced".to_string(),
        });
    }
    if let Some(verdict) = message_files {
        health_level_contributors.push(HealthLevelContributor {
            name: "message_files".to_string(),
            level: verdict.status,
            detail: verdict.detail,
        });
    }
    if let Some(error) = start_failure {
        health_level_contributors.push(HealthLevelContributor {
            name: "mailbox_start".to_string(),
            level: mcp_agent_mail_core::HealthLevel::Red.to_string(),
            detail: format!("the mailbox did not start, so writes are refused: {error}"),
        });
    }
    if mail_refused {
        health_level_contributors.push(HealthLevelContributor {
            name: "mail_refused".to_string(),
            level: mcp_agent_mail_core::HealthLevel::Red.to_string(),
            detail: format!(
                "send_message and reply_message are refused (DURABILITY_DEGRADED): {} archive \
                 writes failed and are not verified as repaired; if this lasts for more than a few \
                 minutes, a supervised restart reruns the archive reconcile",
                metrics.storage.wbq_unrecoverable_errors_total
            ),
        });
    }

    let response = HealthCheckResponse {
        status: if critical_red {
            "error".to_string()
        } else {
            "ok".to_string()
        },
        health_level: effective_level.to_string(),
        environment: config.app_environment.to_string(),
        http_host: config.http_host.clone(),
        http_port: config.http_port,
        database_url: redact_database_url(&config.database_url),
        storage_root: config.storage_root.display().to_string(),
        sqlite_autocommit_write_mode:
            match mcp_agent_mail_db::pool::observed_autocommit_concurrent_mode() {
                Some(true) => "mvcc_concurrent",
                Some(false) => "serialized",
                None => "not_observed",
            }
            .to_string(),
        mvcc_retries: Some(mcp_agent_mail_db::mvcc_retry_metrics()),
        semantic_readiness,
        pool_utilization: pool.as_ref().map(|_| PoolUtilizationResponse {
            pool_count: metrics.db.pool_count,
            max_connections: metrics.db.pool_max_connections,
            active: metrics.db.pool_active_connections,
            idle: metrics.db.pool_idle_connections,
            total: metrics.db.pool_total_connections,
            pending: metrics.db.pool_pending_requests,
            peak_active: metrics.db.pool_peak_active_connections,
            utilization_pct: metrics.db.pool_utilization_pct,
            last_sample_us: metrics.db.pool_last_sample_us,
            sample_stale: pressure_signals.pool_sample_stale,
            acquire_p50_ms: us_to_ms_ceil(metrics.db.pool_acquire_latency_us.p50),
            acquire_p95_ms: us_to_ms_ceil(metrics.db.pool_acquire_latency_us.p95),
            acquire_p99_ms: us_to_ms_ceil(metrics.db.pool_acquire_latency_us.p99),
            over_80_for_s,
            warning: over_80_for_s >= 300,
        }),
        timeout_diagnostics: timeout_diagnostics_response(
            &timeout_diagnostics,
            config.health_commit_coalescer_p99_degraded_ms,
        ),
        lock_activity,
        queues: Some({
            // Before lazy worker initialization these gauges are zero. Report
            // the configured limits without starting workers or rewriting the
            // observation; retain actual nonzero running-worker limits.
            let wbq_capacity = match metrics.storage.wbq_capacity {
                0 => u64::try_from(config.wbq_channel_capacity).unwrap_or(u64::MAX),
                observed => observed,
            };
            let commit_soft_cap = match metrics.storage.commit_soft_cap {
                0 => mcp_agent_mail_storage::COMMIT_COALESCER_SOFT_CAP,
                observed => observed,
            };
            let wbq_over_80_for_s = if metrics.storage.wbq_over_80_since_us == 0 {
                0
            } else {
                now_us
                    .saturating_sub(metrics.storage.wbq_over_80_since_us)
                    .saturating_div(1_000_000)
            };
            let wbq_utilization_pct = percentage_clamped(metrics.storage.wbq_depth, wbq_capacity);

            let commit_over_80_for_s = if metrics.storage.commit_over_80_since_us == 0 {
                0
            } else {
                now_us
                    .saturating_sub(metrics.storage.commit_over_80_since_us)
                    .saturating_div(1_000_000)
            };
            let commit_utilization_pct =
                percentage_clamped(metrics.storage.commit_pending_requests, commit_soft_cap);

            QueuesHealthResponse {
                wbq: WbqQueueHealthResponse {
                    depth: metrics.storage.wbq_depth,
                    capacity: wbq_capacity,
                    utilization_pct: wbq_utilization_pct,
                    peak_depth: metrics.storage.wbq_peak_depth,
                    enqueued_total: metrics.storage.wbq_enqueued_total,
                    drained_total: metrics.storage.wbq_drained_total,
                    errors_total: metrics.storage.wbq_errors_total,
                    backpressure_total: metrics.storage.wbq_fallbacks_total,
                    latency_p50_ms: us_to_ms_ceil(metrics.storage.wbq_queue_latency_us.p50),
                    latency_p95_ms: us_to_ms_ceil(metrics.storage.wbq_queue_latency_us.p95),
                    latency_p99_ms: us_to_ms_ceil(metrics.storage.wbq_queue_latency_us.p99),
                    over_80_for_s: wbq_over_80_for_s,
                    warning: wbq_over_80_for_s >= 300,
                },
                commit_coalescer: CommitCoalescerHealthResponse {
                    pending_requests: metrics.storage.commit_pending_requests,
                    soft_cap: commit_soft_cap,
                    utilization_pct: commit_utilization_pct,
                    peak_pending_requests: metrics.storage.commit_peak_pending_requests,
                    enqueued_total: metrics.storage.commit_enqueued_total,
                    drained_total: metrics.storage.commit_drained_total,
                    errors_total: metrics.storage.commit_errors_total,
                    retired_requests_total: metrics.storage.commit_retired_requests_total,
                    repair_inventory: Some(repair_inventory),
                    sync_fallbacks_total: metrics.storage.commit_sync_fallbacks_total,
                    latency_p50_ms: us_to_ms_ceil(metrics.storage.commit_queue_latency_us.p50),
                    latency_p95_ms: us_to_ms_ceil(metrics.storage.commit_queue_latency_us.p95),
                    latency_p99_ms: us_to_ms_ceil(metrics.storage.commit_queue_latency_us.p99),
                    degraded_p99_bound_ms: config.health_commit_coalescer_p99_degraded_ms,
                    functionally_degraded: coalescer_latency_level
                        != mcp_agent_mail_core::HealthLevel::Green,
                    over_80_for_s: commit_over_80_for_s,
                    warning: commit_over_80_for_s >= 300
                        || coalescer_latency_level != mcp_agent_mail_core::HealthLevel::Green
                        || coalescer_retirement_level != mcp_agent_mail_core::HealthLevel::Green,
                },
                archive_lag: ArchiveLagHealthResponse::from_sample(
                    &archive_lag,
                    unavailable_archive_lock,
                    archive_lag_warn_us,
                    archive_lag_critical_us,
                ),
            }
        }),
        disk: disk_sample.as_ref().map(|s| DiskHealthResponse {
            storage_root: config.storage_root.display().to_string(),
            storage_probe_path: s.storage_probe_path.display().to_string(),
            db_probe_path: s.db_probe_path.as_ref().map(|p| p.display().to_string()),
            storage_free_bytes: s.storage_free_bytes,
            db_free_bytes: s.db_free_bytes,
            effective_free_bytes: s.effective_free_bytes,
            pressure: s.pressure.label().to_string(),
            archive_writes_disabled: matches!(
                s.pressure,
                mcp_agent_mail_core::disk::DiskPressure::Critical
                    | mcp_agent_mail_core::disk::DiskPressure::Fatal
            ),
            warning_threshold_mb: config.disk_space_warning_mb,
            critical_threshold_mb: config.disk_space_critical_mb,
            fatal_threshold_mb: config.disk_space_fatal_mb,
            errors: s.errors.clone(),
        }),
        retention: retention.ok().flatten(),
        integrity: Some(IntegrityHealthResponse {
            last_ok_ts: integrity_metrics.last_ok_ts,
            last_check_ts: integrity_metrics.last_check_ts,
            last_full_check_ts: integrity_metrics.last_full_check_ts,
            last_check_kind: integrity_metrics.last_check_kind,
            last_check_outcome: integrity_metrics.last_check_outcome,
            last_full_check_outcome: integrity_metrics.last_full_check_outcome,
            checks_total: integrity_metrics.checks_total,
            failures_total: integrity_metrics.failures_total,
            failures_since_last_ok: integrity_metrics.failures_since_last_ok,
            never_written_orphan_pages: integrity_metrics.never_written_orphan_pages,
        }),
        lexical_backfill: pool
            .as_ref()
            .map(mcp_agent_mail_db::search_service::lexical_backfill_health),
        circuit_breakers: Some(mcp_agent_mail_db::db_health_status()),
        semantic_indexing: mcp_agent_mail_db::search_service::semantic_indexing_health(),
        two_tier_indexing: mcp_agent_mail_db::search_service::two_tier_indexing_health(),
        recovery,
        verdicts,
        failing_verdicts,
        health_level_contributors,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Idempotently create or ensure a project exists.
///
/// # Parameters
/// - `human_key`: Absolute path to the project directory (REQUIRED)
/// - `identity_mode`: Optional override for project identity resolution
///
/// # Returns
/// Project descriptor with id, slug, `human_key`, `created_at`
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Idempotently create or ensure a project exists for the given human key.\n\nWhen to use\n-----------\n- First call in a workflow targeting a new repo/path identifier.\n- As a guard before registering agents or sending messages.\n\nHow it works\n------------\n- Validates that `human_key` is an absolute directory path (the agent's working directory).\n- Computes a stable slug from `human_key` (lowercased, safe characters) so\n  multiple agents can refer to the same project consistently.\n- Ensures DB row exists and that the on-disk archive is initialized\n  (e.g., `messages/`, `agents/`, `file_reservations/` directories).\n\nCRITICAL: Project Identity Rules\n---------------------------------\n- The `human_key` MUST be the absolute path to the agent's working directory\n- Two agents working in the SAME directory path are working on the SAME project\n- Example: Both agents in /data/projects/smartedgar_mcp \u{2192} SAME project\n- Sibling projects are DIFFERENT directories (e.g., /data/projects/smartedgar_mcp\n  vs /data/projects/smartedgar_mcp_frontend)\n\nParameters\n----------\nhuman_key : str\n    The absolute path to the agent's working directory (e.g., \"/data/projects/backend\").\n    This MUST be an absolute path, not a relative path or arbitrary slug.\n    This is the canonical identifier for the project - all agents working in this\n    directory will share the same project identity.\n\nReturns\n-------\ndict\n    Minimal project descriptor: { id, slug, human_key, created_at }.\n\nExamples\n--------\nJSON-RPC:\n```json\n{\n  \"jsonrpc\": \"2.0\",\n  \"id\": \"2\",\n  \"method\": \"tools/call\",\n  \"params\": {\"name\": \"ensure_project\", \"arguments\": {\"human_key\": \"/data/projects/backend\"}}\n}\n```\n\nCommon mistakes\n---------------\n- Passing a relative path (e.g., \"./backend\") instead of an absolute path\n- Using arbitrary slugs instead of the actual working directory path\n- Creating separate projects for the same directory with different slugs\n\nIdempotency\n-----------\n- Safe to call multiple times. If the project already exists, the existing\n  record is returned and the archive is ensured on disk (no destructive changes)."
)]
pub async fn ensure_project(
    ctx: &McpContext,
    human_key: String,
    identity_mode: Option<String>,
) -> McpResult<String> {
    if !Path::new(&human_key).is_absolute() {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Invalid argument value: human_key must be an absolute directory path, got: '{human_key}'. \
Use the agent's working directory path (e.g., '/data/projects/backend' on Unix or 'C:\\\\projects\\\\backend' on Windows). \
Check that all parameters have valid values."
            ),
            true,
            json!({
                "field": "human_key",
                "error_detail": human_key,
            }),
        ));
    }

    let config = &Config::get();
    require_project_mailbox(config, &human_key)?;
    let pool = get_db_pool_for_request(ctx)?;

    // Log identity_mode if provided (future: resolve project identity via git remotes, etc.)
    if let Some(mode) = identity_mode {
        tracing::debug!("ensure_project identity_mode={mode}");
    }

    let row = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::ensure_project(ctx.cx(), &pool, &human_key).await,
    )?;
    enqueue_project_semantic_index(&row);

    // Ensure the git archive directory exists for this project and persist
    // canonical project metadata for DB reconstruction.
    match mcp_agent_mail_storage::ensure_archive(config, &row.slug) {
        Ok(archive) => {
            if let Err(e) = mcp_agent_mail_storage::write_project_metadata_with_config(
                &archive,
                config,
                &row.human_key,
                row.id.unwrap_or(0),
                row.created_at,
            ) {
                tracing::warn!(
                    "Failed to persist project metadata for project '{}': {e}",
                    row.slug
                );
            }
        }
        Err(e) => {
            tracing::warn!("Failed to ensure archive for project '{}': {e}", row.slug);
        }
    }

    // Always return extended format with identity fields (null when not resolved)
    let mut identity = mcp_agent_mail_core::resolve_project_identity(&human_key);
    identity.slug.clone_from(&row.slug);

    let response = ProjectWithIdentityResponse {
        id: row.id.unwrap_or(0),
        created_at: micros_to_iso(row.created_at),
        identity,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

/// Register or update an agent identity within a project.
///
/// # Parameters
/// - `project_key`: Project human key or slug
/// - `program`: Agent program (e.g., "claude-code", "codex-cli")
/// - `model`: Model identifier (e.g., "opus-4.5", "gpt5-codex")
/// - `name`: Optional agent name (auto-generated if omitted)
/// - `task_description`: Optional current task description
/// - `attachments_policy`: Optional attachment handling policy
/// - `reaper_exempt`: Optional bool to exempt agent from the inactivity reaper (default: false)
/// - `pane_id`: Optional tmux pane identifier. HTTP clients should pass the
///   caller pane explicitly; stdio callers may omit it.
/// - `tmux_socket_path`: Optional absolute socket path of the tmux server
///   `pane_id` lives on (GH#310). The HTTP daemon derives it from the
///   `X-Tmux-Socket` header the `am` CLI sends and ignores body values.
/// - `return_registration_token`: Defaults to `true` for compatibility with
///   existing MCP clients. Pass `false` to omit the bearer credential from
///   transcript-visible results; the token is still rotated and persisted.
///
/// # Returns
/// Agent profile with all fields
///
/// # Conformance
/// Python-parity.
#[allow(clippy::too_many_lines)]
#[expect(
    clippy::too_many_arguments,
    reason = "MCP tool signatures mirror the public JSON-RPC schema"
)]
#[tool(
    description = "Create or update an agent identity within a project and persist its profile to Git.\n\nWhen to use\n-----------\n- At the start of a coding session by any automated agent.\n- To update an existing agent's program/model/task metadata and bump last_active.\n\nSemantics\n---------\n- If `name` is omitted, a fresh adjective+noun name is auto-generated, with a random suffix after bounded short-name collisions.\n- Reusing the same `name` updates the profile (program/model/task) and\n  refreshes `last_active_ts`; it does not unretire an identity. Use authenticated `unretire_agent` to resume a retired identity.\n- A `profile.json` file is written under `agents/<Name>/` in the project archive.\n\nAgent Naming Rules\n------------------\n- Omit `name` for a fresh name such as \"GreenLake\" or \"BlueDog\". Crowded projects use an adjective+noun prefix plus '-' and 32 random hex digits; retired names remain reserved.\n- Explicit names may also be task identifiers such as \"app-x-refactor\", \"worker_42\", or \"api.review\".\n- Task identifiers start with an ASCII letter or digit, contain '.', '_' or '-', and use only ASCII letters, digits and those separators (at most 128 characters).\n- Reserved program/model/operator identities, broadcast tokens, template placeholders, '..', trailing dots and device names are rejected.\n- Adjective+noun names normalize to PascalCase; task identifiers retain their spelling.\n- Names are case-insensitive unique within each project; use the canonical name returned by registration.\n\nParameters\n----------\nproject_key : str\n    The same human key you passed to `ensure_project` (or equivalent identifier).\nprogram : str\n    The agent program (e.g., \"codex-cli\", \"claude-code\").\nmodel : str\n    The underlying model (e.g., \"gpt5-codex\", \"opus-4.1\").\nname : Optional[str]\n    An adjective+noun name (e.g., \"BlueLake\") or a safe task identifier (e.g., \"app-x-refactor\").\n    If omitted, a fresh name is auto-generated, using a random suffix when short names collide.\n    Names are unique per project; passing the same name updates the profile.\ntask_description : str\n    Short description of current focus (shows up in directory listings).\n\nReturns\n-------\ndict\n    { id, name, program, model, task_description, inception_ts, last_active_ts, project_id }\n\nExamples\n--------\nRegister with auto-generated name:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"3\",\"method\":\"tools/call\",\"params\":{\"name\":\"register_agent\",\"arguments\":{\n  \"project_key\":\"/data/projects/backend\",\"program\":\"codex-cli\",\"model\":\"gpt5-codex\",\"task_description\":\"Auth refactor\"\n}}}\n```\n\nRegister with explicit task name:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"4\",\"method\":\"tools/call\",\"params\":{\"name\":\"register_agent\",\"arguments\":{\n  \"project_key\":\"/data/projects/backend\",\"program\":\"claude-code\",\"model\":\"opus-4.1\",\"name\":\"app-x-refactor\",\"task_description\":\"Navbar redesign\"\n}}}\n```\n\nPitfalls\n--------\n- Unsafe or reserved names are rejected before an identity is created.\n- Names are case-insensitive unique. If you see \"already in use\", pick another or omit `name`.\n- Use the same `project_key` consistently across cooperating agents.\n\nOptional cryptographic proof gate\n---------------------------------\nBy default registration is self-asserted (no proof needed). When the operator enables\n`[registration.proof_gate]`, pass a signed proof bundle as `registration_proof` (a JSON\nstring binding identity, project_key, program, model, capability scope, issued_at,\nexpires_at, and a nonce, signed by a configured trust-anchor Ed25519 key). When the gate\nis enabled, registration fails closed (no agent is created) if the proof is missing,\nmalformed, untrusted, expired, replayed, or does not match the requested identity/scope."
)]
pub async fn register_agent(
    ctx: &McpContext,
    project_key: String,
    program: String,
    model: String,
    name: Option<String>,
    task_description: Option<String>,
    attachments_policy: Option<String>,
    reaper_exempt: Option<bool>,
    pane_id: Option<String>,
    // Absolute socket path of the tmux server `pane_id` belongs to (the first
    // field of the caller's `$TMUX`). Pane ids are only unique per server, so
    // without it a pane id from another server would be looked up on this
    // process's ambient tmux (GH#310). Over HTTP the daemon fills this from the
    // `X-Tmux-Socket` header and ignores any body value; stdio callers may pass
    // it explicitly. Ignored when `pane_id` is absent.
    tmux_socket_path: Option<String>,
    registration_proof: Option<String>,
    return_registration_token: Option<bool>,
) -> McpResult<String> {
    register_agent_with_token_policy(
        ctx,
        project_key,
        program,
        model,
        name,
        task_description,
        attachments_policy,
        reaper_exempt,
        pane_id,
        tmux_socket_path,
        registration_proof,
        TokenPolicy::Rotate,
        return_registration_token.unwrap_or(true),
    )
    .await
}

/// What a registration does to an existing agent's registration token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenPolicy {
    /// Issue a fresh token, as `register_agent` always does: the most recent
    /// registrant is the one that can prove it owns the name.
    Rotate,
    /// Leave an existing agent's token alone and do not return it; an agent
    /// registered for the first time still gets one. For tools that register
    /// only as a convenience (`macro_prepare_thread`), where rotating would
    /// silently invalidate the running agent's `sender_token`.
    KeepExisting,
}

/// `register_agent` with an explicit [`TokenPolicy`].
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(crate) async fn register_agent_with_token_policy(
    ctx: &McpContext,
    project_key: String,
    program: String,
    model: String,
    name: Option<String>,
    task_description: Option<String>,
    attachments_policy: Option<String>,
    reaper_exempt: Option<bool>,
    pane_id: Option<String>,
    tmux_socket_path: Option<String>,
    registration_proof: Option<String>,
    token_policy: TokenPolicy,
    echo_token: bool,
) -> McpResult<String> {
    use mcp_agent_mail_core::models::{detect_agent_name_mistake, generate_agent_name};

    let tmux_socket_path = validated_tmux_socket_path(tmux_socket_path.as_deref())?;

    // Validate program and model are non-empty
    let program = program.trim().to_string();
    if program.is_empty() {
        return Err(legacy_tool_error(
            "EMPTY_PROGRAM",
            "program cannot be empty. Provide the name of your AI coding tool \
             (e.g., 'claude-code', 'codex-cli', 'cursor', 'cline').",
            true,
            json!({ "provided": program }),
        ));
    }

    let model = model.trim().to_string();
    if model.is_empty() {
        return Err(legacy_tool_error(
            "EMPTY_MODEL",
            "model cannot be empty. Provide the underlying model identifier \
             (e.g., 'claude-opus-4.5', 'gpt-4-turbo', 'claude-sonnet-4').",
            true,
            json!({ "provided": model }),
        ));
    }

    let pool = get_db_pool_for_request(ctx)?;

    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    // Validate the explicit agent name if one was provided. When `name` is
    // omitted the fresh-name draw happens later (GH#213): the auto path must
    // NEVER upsert onto an existing agent's row, so it claims a name through
    // the strict insert-if-absent query with bounded redraws on collision.
    let explicit_name: Option<String> = match name {
        Some(n) => {
            let n = n.trim();
            if n.is_empty() {
                return Err(legacy_tool_error(
                    "EMPTY_AGENT_NAME",
                    "name cannot be empty. Omit the `name` parameter to auto-generate a valid \
                     adjective+noun agent name.",
                    true,
                    json!({ "provided": n }),
                ));
            } else if let Some(normalized) = mcp_agent_mail_core::models::normalize_agent_name(n) {
                Some(normalized)
            } else {
                let (err_type, msg) = detect_agent_name_mistake(n).unwrap_or_else(|| {
                    (
                        "INVALID_AGENT_NAME",
                        format!(
                            "Invalid agent name format: '{n}'. Use an adjective+noun name (e.g., 'GreenLake') or a safe task identifier (e.g., 'app-x-refactor', 'worker_42'). Task identifiers must start with an ASCII letter or digit, contain '.', '_' or '-', and use only ASCII letters, digits and those separators (at most 128 characters). Reserved identities, template placeholders, '..', trailing dots and device names are not allowed. Omit the 'name' parameter to auto-generate a valid name."
                        ),
                    )
                });
                return Err(legacy_tool_error(
                    err_type,
                    msg,
                    true,
                    json!({ "provided": n }),
                ));
            }
        }
        None => None,
    };

    // Validate and normalize attachments_policy (case-insensitive, trimmed)
    let raw_policy = attachments_policy.unwrap_or_else(|| "auto".to_string());
    let policy = raw_policy.trim().to_ascii_lowercase();
    if !is_valid_attachments_policy(&policy) {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Invalid argument value: Invalid attachments_policy '{raw_policy}'. \
Must be: auto, inline, file, or none. \
Check that all parameters have valid values."
            ),
            true,
            json!({
                "field": "attachments_policy",
                "error_detail": raw_policy,
            }),
        ));
    }

    // Optional cryptographic proof gate (off by default). When enabled via
    // `[registration.proof_gate]` config, a valid signed proof bundle binding
    // this exact identity/project/program/model/scope is required before any
    // row is written; otherwise this fails closed. When disabled this is a
    // no-op and registration keeps the self-asserted identity model unchanged.
    // Placed AFTER name/policy resolution (so the proof is checked against the
    // final agent name) and BEFORE the DB write (so a bad proof never
    // registers). This is the chokepoint for every EXPLICIT registration entry
    // point (macros call this function; the tool is re-exported once), and the
    // ONLY place a `registration_proof` bundle is actually verified. The two
    // IMPLICIT auto-register paths that cannot supply a proof —
    // `messaging::resolve_or_register_agent` (send_message to an unknown
    // recipient) and `contacts::resolve_or_register_sender` (request_contact
    // with an unknown from_agent) — are separately guarded to FAIL CLOSED when
    // the gate is enabled via `proof_gate::reject_auto_registration_if_enabled`,
    // so the identity namespace has no ungated side door.
    //
    // For the auto-generated-name path the gate is enforced INSIDE
    // `claim_fresh_auto_named_agent` against each candidate name (still before
    // any row is written), so the "checked against the final agent name"
    // invariant holds across redraws.
    if let Some(agent_name) = explicit_name.as_deref() {
        crate::proof_gate::enforce(
            ctx.cx(),
            &pool,
            &crate::proof_gate::RegistrationRequest {
                agent_name,
                project_key: &project_key,
                program: &program,
                model: &model,
                granted_capabilities: DEFAULT_AGENT_CAPABILITIES,
                proof: registration_proof.as_deref(),
            },
        )
        .await?;
    }

    // GH#279 (opt-in): naming an existing agent never binds it to this
    // session, and a session that holds another identity in this project may
    // not rewrite this agent's profile or rotate its token.
    let existing_before = if crate::session_identity::enabled()
        && let Some(agent_name) = explicit_name.as_deref()
    {
        match mcp_agent_mail_db::queries::get_agent(ctx.cx(), &pool, project_id, agent_name).await {
            asupersync::Outcome::Ok(existing) => {
                Some(refresh_credential_agent(ctx, &pool, &existing).await?)
            }
            Outcome::Err(mcp_agent_mail_db::DbError::NotFound { .. }) => None,
            outcome => Some(db_outcome_to_mcp_result(outcome)?),
        }
    } else {
        None
    };
    if let Some(existing) = &existing_before {
        crate::session_identity::authorize_actor(ctx, existing, false, "re-register")?;
    }
    #[cfg(test)]
    tests::after_registration_preflight();

    // Only a successful create establishes a new session identity. A missing
    // preflight row does not: another registrant can win the insertion race,
    // and a trusted-local upsert of its row is not proof of ownership.
    let mut created_this_call = false;
    let mut row = if let Some(agent_name) = explicit_name {
        // Under session-bound identity, "absent" from the preflight cannot
        // authorize a later upsert: another session may create the same name
        // between the SELECT and UPDATE. Claim a genuinely fresh row first.
        // If the unique constraint says another writer won, resolve that row
        // and authorize it before any profile/token mutation.
        if crate::session_identity::enabled() && existing_before.is_none() {
            match mcp_agent_mail_db::queries::create_agent(
                ctx.cx(),
                &pool,
                project_id,
                &agent_name,
                &program,
                &model,
                task_description.as_deref(),
                Some(&policy),
            )
            .await
            {
                Outcome::Ok(created) => {
                    created_this_call = true;
                    if reaper_exempt == Some(true) {
                        db_outcome_to_mcp_result(
                            register_agent_db_with_retry(
                                ctx,
                                &pool,
                                project_id,
                                &agent_name,
                                &program,
                                &model,
                                task_description.as_deref(),
                                &policy,
                                reaper_exempt,
                                Some(&created),
                            )
                            .await,
                        )?
                    } else {
                        created
                    }
                }
                Outcome::Err(mcp_agent_mail_db::DbError::Duplicate { .. }) => {
                    let raced = db_outcome_to_mcp_result(
                        mcp_agent_mail_db::queries::get_agent(
                            ctx.cx(),
                            &pool,
                            project_id,
                            &agent_name,
                        )
                        .await,
                    )?;
                    let raced = refresh_credential_agent(ctx, &pool, &raced).await?;
                    crate::session_identity::authorize_actor(ctx, &raced, false, "re-register")?;
                    db_outcome_to_mcp_result(
                        register_agent_db_with_retry(
                            ctx,
                            &pool,
                            project_id,
                            &agent_name,
                            &program,
                            &model,
                            task_description.as_deref(),
                            &policy,
                            reaper_exempt,
                            Some(&raced),
                        )
                        .await,
                    )?
                }
                Outcome::Err(error) => return Err(db_error_to_mcp_error(error)),
                Outcome::Cancelled(_) => return Err(McpError::request_cancelled()),
                Outcome::Panicked(panic) => {
                    return Err(McpError::internal_error(format!(
                        "Internal panic: {}",
                        panic.message()
                    )));
                }
            }
        } else {
            // Explicit name: documented upsert/idempotent-re-registration
            // semantics (refresh program/model/task, bump last_active_ts).
            db_outcome_to_mcp_result(
                register_agent_db_with_retry(
                    ctx,
                    &pool,
                    project_id,
                    &agent_name,
                    &program,
                    &model,
                    task_description.as_deref(),
                    &policy,
                    reaper_exempt,
                    existing_before.as_ref(),
                )
                .await,
            )?
        }
    } else {
        // No name given: draw a FRESH name. A random draw that collides with
        // an already-registered agent must redraw, never merge onto that
        // agent's row (GH#213).
        let row = claim_fresh_auto_named_agent(
            ctx,
            &pool,
            &project_key,
            project_id,
            &program,
            &model,
            task_description.as_deref(),
            &policy,
            registration_proof.as_deref(),
            generate_agent_name(),
            generate_agent_name,
        )
        .await?;
        created_this_call = true;
        if reaper_exempt == Some(true) {
            // `create_agent` cannot set reaper_exempt; apply it with the
            // idempotent explicit-name upsert on the row we just created
            // (safe: the name is now provably ours in this project).
            db_outcome_to_mcp_result(
                register_agent_db_with_retry(
                    ctx,
                    &pool,
                    project_id,
                    &row.name,
                    &program,
                    &model,
                    task_description.as_deref(),
                    &policy,
                    reaper_exempt,
                    Some(&row),
                )
                .await,
            )?
        } else {
            row
        }
    };
    enqueue_agent_semantic_index(&row);

    // Generate and persist a registration token for sender identity verification.
    // Under TokenPolicy::Rotate every registration (new or update) rotates the
    // token so that only the most recent registrant can prove ownership; under
    // KeepExisting an agent that already has one keeps it (and it is not
    // returned).
    let keep_existing_token = token_policy == TokenPolicy::KeepExisting
        && row
            .registration_token
            .as_deref()
            .is_some_and(|token| !token.is_empty());
    let mut registration_token = if keep_existing_token {
        String::new()
    } else {
        match mcp_agent_mail_core::setup::generate_registration_token() {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!(
                    "failed to generate registration_token for agent {}: {error}",
                    row.name
                );
                String::new()
            }
        }
    };
    if !registration_token.is_empty() && row.id.is_some() {
        let token_update =
            persist_agent_registration_token_with_retry(ctx, &pool, &row, &registration_token)
                .await;
        if let Err(e) = db_outcome_to_mcp_result(token_update) {
            if crate::tool_error_code(&e) == Some("SESSION_IDENTITY_MISMATCH") {
                return Err(e);
            }
            ctx.ensure_live()?;
            tracing::warn!(
                "failed to persist registration_token for agent {}: {e}",
                row.name
            );
            // Do not cache or return a token that was not persisted.
            registration_token.clear();
        }
    }

    // Update the in-memory row so the cache receives the freshly persisted token.
    // Without this, resolve_agent would serve a stale AgentRow (token = None)
    // and sender_token verification in send_message would silently downgrade
    // to unverified.  Only set when persistence succeeded.
    if !registration_token.is_empty() {
        row.registration_token = Some(registration_token.clone());
    }

    // GH#279 (opt-in): this session established the agent when it created
    // it, or already held it.
    if created_this_call || crate::session_identity::holds(ctx, &row) {
        crate::session_identity::bind(ctx, &row);
    }

    // Invalidate + repopulate read cache after mutation. Scope to the live
    // pool's identity key so subsequent reads against the same pool
    // (resolve_agent → queries::get_agent) see the freshly persisted row
    // instead of the pre-update entry. Other pools (archive snapshots) keep
    // their own scoped caches and will refresh on their next miss; we
    // intentionally do not invalidate them here because their agent IDs may
    // legitimately differ from the live pool's. See mcp_agent_mail_rust#106.
    let pool_scope = pool.sqlite_identity_key();
    mcp_agent_mail_db::read_cache().invalidate_agent_scoped(
        &pool_scope,
        project_id,
        &row.name,
        row.id,
    );
    mcp_agent_mail_db::read_cache().put_agent_scoped(&pool_scope, &row);

    // Write agent profile to git archive (best-effort)
    let config = &Config::get();
    let agent_json = agent_archive_profile_json(&row, None);
    try_write_agent_profile(config, &project.slug, &agent_json);

    // Write per-pane identity file (best-effort, only when $TMUX_PANE is set)
    if let Some(result) = mcp_agent_mail_core::write_identity_with_optional_pane_on_server(
        &project.human_key,
        pane_id.as_deref(),
        mcp_agent_mail_core::TmuxServer::from_validated(tmux_socket_path.as_deref()),
        &row.name,
    ) {
        match result {
            Ok(path) => {
                tracing::debug!("wrote pane identity file: {}", path.display());
            }
            Err(e) => {
                tracing::warn!("failed to write pane identity file: {e}");
            }
        }
    }

    let response = AgentResponse {
        id: row.id.unwrap_or(0),
        name: row.name,
        program: row.program,
        model: row.model,
        task_description: row.task_description,
        inception_ts: micros_to_iso(row.inception_ts),
        last_active_ts: micros_to_iso(row.last_active_ts),
        project_id: row.project_id,
        attachments_policy: row.attachments_policy,
        reaper_exempt: row.reaper_exempt != 0,
        capabilities: DEFAULT_AGENT_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        // A kept or unpersisted credential must never reach the caller.
        registration_token: (echo_token && !registration_token.is_empty())
            .then_some(registration_token),
        registration_token_returned: (!echo_token).then_some(false),
        retired_at: row.retired_at.map(micros_to_iso),
        deregistered_at: None,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

/// Create a new, unique agent identity.
///
/// Always creates a new identity with a fresh unique name (never updates existing).
///
/// # Parameters
/// - `project_key`: Project human key or slug
/// - `program`: Agent program
/// - `model`: Model identifier
/// - `name_hint`: Optional adjective+noun name or safe explicit task identifier
/// - `task_description`: Optional current task description
/// - `attachments_policy`: Optional attachment handling policy
/// - `pane_id`: Optional tmux pane identifier. HTTP clients should pass the
///   caller pane explicitly; stdio callers may omit it.
/// - `tmux_socket_path`: Optional absolute socket path of the tmux server
///   `pane_id` lives on (GH#310). The HTTP daemon derives it from the
///   `X-Tmux-Socket` header the `am` CLI sends and ignores body values.
/// - `return_registration_token`: When `true` (default), the response includes
///   the freshly-minted `registration_token`. When `false`, the token is
///   omitted from the tool result (transcript safety, GH#255 / Python issue
///   #154); the token is still generated and persisted server-side.
///
/// # Returns
/// New agent profile
///
/// # Conformance
/// Python-parity.
#[allow(clippy::too_many_lines)]
#[expect(
    clippy::too_many_arguments,
    reason = "MCP tool signatures mirror the public JSON-RPC schema"
)]
#[tool(
    description = "Create a new, unique agent identity and persist its profile to Git.\n\nHow this differs from `register_agent`\n--------------------------------------\n- Always creates a new identity with a fresh unique name (never updates an existing one).\n- `name_hint`, if provided, must be a valid adjective+noun name or safe task identifier and must be available,\n  otherwise an error is raised. Without a hint, a fresh adjective+noun name is generated, with a random suffix after bounded short-name collisions.\n\nAgent Naming Rules\n------------------\n- Omit `name_hint` for a fresh name such as \"GreenCastle\" or \"BlueLake\". Crowded projects use an adjective+noun prefix plus '-' and 32 random hex digits; retired names remain reserved.\n- Explicit hints may also be task identifiers such as \"app-x-refactor\", \"worker_42\", or \"api.review\".\n- Task identifiers start with an ASCII letter or digit, contain '.', '_' or '-', and use only ASCII letters, digits and those separators (at most 128 characters).\n- Reserved program/model/operator identities, broadcast tokens, template placeholders, '..', trailing dots and device names are rejected.\n- Adjective+noun names normalize to PascalCase; task identifiers retain their spelling.\n- Names are case-insensitive unique within each project; a differently cased duplicate is still rejected.\n\nWhen to use\n-----------\n- Spawning a brand new worker agent that should not overwrite an existing profile.\n- Temporary task-specific identities (e.g., short-lived refactor assistants).\n\nReturns\n-------\ndict\n    { id, name, program, model, task_description, inception_ts, last_active_ts, project_id }\n\nExamples\n--------\nAuto-generate name:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"c2\",\"method\":\"tools/call\",\"params\":{\"name\":\"create_agent_identity\",\"arguments\":{\n  \"project_key\":\"/data/projects/backend\",\"program\":\"claude-code\",\"model\":\"opus-4.1\"\n}}}\n```\n\nWith explicit task name hint:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"c1\",\"method\":\"tools/call\",\"params\":{\"name\":\"create_agent_identity\",\"arguments\":{\n  \"project_key\":\"/data/projects/backend\",\"program\":\"codex-cli\",\"model\":\"gpt5-codex\",\"name_hint\":\"worker_42\",\n  \"task_description\":\"DB migration spike\"\n}}}\n```\n\nOptional cryptographic proof gate\n---------------------------------\nSame gate as `register_agent`: by default no proof is needed. When the operator enables\n`[registration.proof_gate]`, pass a signed proof bundle as `registration_proof`; otherwise\nregistration fails closed.\n\nTranscript-safe creation\n------------------------\n`return_registration_token : bool, default true`. When true (default), the response\nincludes the freshly-minted `registration_token`. When false, the token is omitted from\nthe tool result so transcript-visible MCP sessions can satisfy a \"do not echo secrets\ninto scrollback\" contract, and the response carries `registration_token_returned: false`\ninstead. The token still exists server-side (it is generated and persisted either way).\nWhen the operator enables session-bound identity (`MESSAGING_SESSION_IDENTITY=true`),\nthe new identity is bound to this MCP session (stdio process, or Streamable HTTP\nsession via `Mcp-Session-Id`): the session sends and replies as it with\n`verified_sender: true` and no `sender_token`, also under the fail-closed send profile,\nand cannot act as other agents of the project by naming them. Without that setting a\ncaller that opts out of the token echo sends with `verified_sender: false` unless it\nobtains the token through an operator/admin path, and under the fail-closed send profile\na sender token is mandatory.\n\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"c3\",\"method\":\"tools/call\",\"params\":{\"name\":\"create_agent_identity\",\"arguments\":{\n  \"project_key\":\"/data/projects/backend\",\"program\":\"codex-cli\",\"model\":\"gpt5\",\n  \"return_registration_token\":false\n}}}\n```"
)]
pub async fn create_agent_identity(
    ctx: &McpContext,
    project_key: String,
    program: String,
    model: String,
    name_hint: Option<String>,
    task_description: Option<String>,
    attachments_policy: Option<String>,
    pane_id: Option<String>,
    // Absolute socket path of the tmux server `pane_id` belongs to (the first
    // field of the caller's `$TMUX`). Pane ids are only unique per server, so
    // without it a pane id from another server would be looked up on this
    // process's ambient tmux (GH#310). Over HTTP the daemon fills this from the
    // `X-Tmux-Socket` header and ignores any body value; stdio callers may pass
    // it explicitly. Ignored when `pane_id` is absent.
    tmux_socket_path: Option<String>,
    registration_proof: Option<String>,
    return_registration_token: Option<bool>,
) -> McpResult<String> {
    let tmux_socket_path = validated_tmux_socket_path(tmux_socket_path.as_deref())?;
    use mcp_agent_mail_core::models::{detect_agent_name_mistake, generate_agent_name};

    // Validate program and model are non-empty
    let program = program.trim().to_string();
    if program.is_empty() {
        return Err(legacy_tool_error(
            "EMPTY_PROGRAM",
            "program cannot be empty. Provide the name of your AI coding tool \
             (e.g., 'claude-code', 'codex-cli', 'cursor', 'cline').",
            true,
            json!({ "provided": program }),
        ));
    }

    let model = model.trim().to_string();
    if model.is_empty() {
        return Err(legacy_tool_error(
            "EMPTY_MODEL",
            "model cannot be empty. Provide the underlying model identifier \
             (e.g., 'claude-opus-4.5', 'gpt-4-turbo', 'claude-sonnet-4').",
            true,
            json!({ "provided": model }),
        ));
    }

    let pool = get_db_pool_for_request(ctx)?;

    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    // Validate the hint; without one, a name is drawn at insert time below.
    let explicit_name = match name_hint {
        Some(hint) => {
            let hint = hint.trim();
            if hint.is_empty() {
                return Err(legacy_tool_error(
                    "EMPTY_AGENT_NAME",
                    "name_hint cannot be empty. Omit the `name_hint` parameter to auto-generate \
                     a valid adjective+noun agent name.",
                    true,
                    json!({ "provided": hint }),
                ));
            } else if let Some(normalized) = mcp_agent_mail_core::models::normalize_agent_name(hint)
            {
                Some(normalized)
            } else {
                let (err_type, msg) = detect_agent_name_mistake(hint).unwrap_or_else(|| {
                    (
                        "INVALID_AGENT_NAME",
                        format!(
                            "Invalid agent name format: '{hint}'. Use an adjective+noun name (e.g., 'GreenLake') or a safe task identifier (e.g., 'app-x-refactor', 'worker_42'). Task identifiers must start with an ASCII letter or digit, contain '.', '_' or '-', and use only ASCII letters, digits and those separators (at most 128 characters). Reserved identities, template placeholders, '..', trailing dots and device names are not allowed. Omit the 'name_hint' parameter to auto-generate a valid name."
                        ),
                    )
                });
                return Err(legacy_tool_error(
                    err_type,
                    msg,
                    true,
                    json!({ "provided": hint }),
                ));
            }
        }
        None => None,
    };

    // Validate and normalize attachments_policy (case-insensitive, trimmed)
    let raw_policy = attachments_policy.unwrap_or_else(|| "auto".to_string());
    let policy = raw_policy.trim().to_ascii_lowercase();
    if !is_valid_attachments_policy(&policy) {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Invalid argument value: Invalid attachments_policy '{raw_policy}'. \
Must be: auto, inline, file, or none. \
Check that all parameters have valid values."
            ),
            true,
            json!({
                "field": "attachments_policy",
                "error_detail": raw_policy,
            }),
        ));
    }

    let mut row = if let Some(agent_name) = explicit_name {
        // Optional cryptographic proof gate (off by default). Mirrors the gate
        // on `register_agent` so this alternate registration entry point
        // cannot be used to bypass it. No-op when disabled; fail-closed when
        // enabled.
        crate::proof_gate::enforce(
            ctx.cx(),
            &pool,
            &crate::proof_gate::RegistrationRequest {
                agent_name: &agent_name,
                project_key: &project_key,
                program: &program,
                model: &model,
                granted_capabilities: DEFAULT_AGENT_CAPABILITIES,
                proof: registration_proof.as_deref(),
            },
        )
        .await?;

        // Atomic insert-if-absent: eliminates TOCTOU race between a separate
        // get_agent check and register_agent upsert. Returns Duplicate if the
        // name was taken between validation and insert.
        let agent_out = mcp_agent_mail_db::queries::create_agent(
            ctx.cx(),
            &pool,
            project_id,
            &agent_name,
            &program,
            &model,
            task_description.as_deref(),
            Some(&policy),
        )
        .await;

        match agent_out {
            Outcome::Ok(row) => row,
            Outcome::Err(mcp_agent_mail_db::DbError::Duplicate { .. }) => {
                return Err(legacy_tool_error(
                    "INVALID_ARGUMENT",
                    format!(
                        "Invalid argument value: Agent name '{agent_name}' already exists in this project. \
Choose a different name (or omit the name to auto-generate one)."
                    ),
                    true,
                    json!({
                        "field": "name_hint",
                        "error_detail": agent_name,
                    }),
                ));
            }
            Outcome::Err(other) => return Err(db_error_to_mcp_error(other)),
            Outcome::Cancelled(_) => return Err(McpError::request_cancelled()),
            Outcome::Panicked(p) => {
                return Err(McpError::internal_error(format!(
                    "Internal panic: {}",
                    p.message()
                )));
            }
        }
    } else {
        // No hint: draw a fresh name and redraw on collision, as
        // `register_agent` does (GH#213); the proof gate runs per candidate
        // inside. A random draw that hits an existing agent is not the
        // caller's mistake and must not fail the call.
        claim_fresh_auto_named_agent(
            ctx,
            &pool,
            &project_key,
            project_id,
            &program,
            &model,
            task_description.as_deref(),
            &policy,
            registration_proof.as_deref(),
            generate_agent_name(),
            generate_agent_name,
        )
        .await?
    };
    enqueue_agent_semantic_index(&row);

    // Generate and persist a registration token for sender identity verification.
    let mut registration_token = match mcp_agent_mail_core::setup::generate_registration_token() {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(
                "failed to generate registration_token for agent {}: {error}",
                row.name
            );
            String::new()
        }
    };
    if !registration_token.is_empty() && row.id.is_some() {
        let token_update =
            persist_agent_registration_token_with_retry(ctx, &pool, &row, &registration_token)
                .await;
        if let Err(e) = db_outcome_to_mcp_result(token_update) {
            if crate::tool_error_code(&e) == Some("SESSION_IDENTITY_MISMATCH") {
                return Err(e);
            }
            ctx.ensure_live()?;
            tracing::warn!(
                "failed to persist registration_token for agent {}: {e}",
                row.name
            );
            // Do not cache or return a token that was not persisted.
            registration_token.clear();
        }
    }

    // Update the in-memory row so the cache receives the freshly persisted token.
    // Without this, resolve_agent would serve a stale AgentRow (token = None)
    // and sender_token verification in send_message would silently downgrade
    // to unverified.  Only set when persistence succeeded.
    if !registration_token.is_empty() {
        row.registration_token = Some(registration_token.clone());
    }

    // Invalidate + repopulate read cache after mutation. Scope to the live
    // pool's identity key so subsequent reads against the same pool
    // (resolve_agent → queries::get_agent) see the freshly persisted row
    // instead of the pre-update entry. Other pools (archive snapshots) keep
    // their own scoped caches and will refresh on their next miss; we
    // intentionally do not invalidate them here because their agent IDs may
    // legitimately differ from the live pool's. See mcp_agent_mail_rust#106.
    let pool_scope = pool.sqlite_identity_key();
    mcp_agent_mail_db::read_cache().invalidate_agent_scoped(
        &pool_scope,
        project_id,
        &row.name,
        row.id,
    );
    mcp_agent_mail_db::read_cache().put_agent_scoped(&pool_scope, &row);

    // Write agent profile to git archive (best-effort)
    let config = &Config::get();
    let agent_json = agent_archive_profile_json(&row, None);
    try_write_agent_profile(config, &project.slug, &agent_json);

    // Write per-pane identity file (best-effort, only when $TMUX_PANE is set)
    if let Some(result) = mcp_agent_mail_core::write_identity_with_optional_pane_on_server(
        &project.human_key,
        pane_id.as_deref(),
        mcp_agent_mail_core::TmuxServer::from_validated(tmux_socket_path.as_deref()),
        &row.name,
    ) {
        match result {
            Ok(path) => {
                tracing::debug!("wrote pane identity file: {}", path.display());
            }
            Err(e) => {
                tracing::warn!("failed to write pane identity file: {e}");
            }
        }
    }

    // GH#279 (opt-in): a freshly created identity belongs to this session, so
    // it can act as that agent without the token in its transcript.
    crate::session_identity::bind(ctx, &row);

    // Transcript safety (GH#255, Python-parity with issue #154): when the
    // caller opts out of the token echo, omit the token from the tool result
    // entirely and mark the omission explicitly. The token was still
    // generated and persisted above, so the identity is fully functional;
    // the caller has simply chosen not to have the secret echoed into a
    // transcript-visible MCP response.
    let echo_token = return_registration_token.unwrap_or(true);

    let response = AgentResponse {
        id: row.id.unwrap_or(0),
        name: row.name,
        program: row.program,
        model: row.model,
        task_description: row.task_description,
        inception_ts: micros_to_iso(row.inception_ts),
        last_active_ts: micros_to_iso(row.last_active_ts),
        project_id: row.project_id,
        attachments_policy: row.attachments_policy,
        reaper_exempt: row.reaper_exempt != 0,
        capabilities: DEFAULT_AGENT_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        registration_token: (echo_token && !registration_token.is_empty())
            .then_some(registration_token),
        registration_token_returned: (!echo_token).then_some(false),
        retired_at: row.retired_at.map(micros_to_iso),
        deregistered_at: None,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

fn credential_authentication_error(agent_name: &str) -> McpError {
    legacy_tool_error(
        "AUTHENTICATION_REQUIRED",
        format!(
            "Changing the bearer credential for agent '{agent_name}' requires its current non-empty registration_token. The credential may already have been rotated or revoked."
        ),
        false,
        json!({
            "agent_name": agent_name,
            "token_param": "registration_token",
            "reason": "current_token_required",
        }),
    )
}

/// A cache entry can resolve an identity, but cannot authorize a bearer token:
/// concurrent readers may repopulate it after a rotation invalidates it.
pub(crate) async fn refresh_credential_agent(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    agent: &mcp_agent_mail_db::AgentRow,
) -> McpResult<mcp_agent_mail_db::AgentRow> {
    let agent_id = agent
        .id
        .ok_or_else(|| McpError::internal_error("Agent row missing id"))?;
    let current = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent_by_id_fresh(ctx.cx(), pool, agent_id).await,
    )?;
    if current.project_id != agent.project_id || current.name != agent.name {
        return Err(credential_authentication_error(&agent.name));
    }
    Ok(current)
}

async fn change_agent_token(
    ctx: &McpContext,
    project_key: &str,
    agent_name: &str,
    registration_token: &str,
    replacement_token: Option<String>,
    return_registration_token: bool,
) -> McpResult<String> {
    if registration_token.is_empty() {
        return Err(credential_authentication_error(agent_name));
    }
    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_existing_project(ctx, &pool, project_key).await?;
    let project_id = project
        .id
        .ok_or_else(|| McpError::internal_error("Project row missing id"))?;
    let agent = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent(ctx.cx(), &pool, project_id, agent_name).await,
    )?;
    let agent_id = agent
        .id
        .ok_or_else(|| McpError::internal_error("Agent row missing id"))?;
    // The cache is only a name-to-canonical-ID hint. Authentication and the
    // mutation happen together against authoritative state in the DB helper.
    let updated = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::compare_and_swap_agent_registration_token(
            ctx.cx(),
            &pool,
            project_id,
            agent_id,
            &agent.name,
            registration_token,
            replacement_token.as_deref(),
        )
        .await,
    )?
    .ok_or_else(|| credential_authentication_error(&agent.name))?;

    let rotated = replacement_token.is_some();
    let echo_token = rotated && return_registration_token;
    let mut response = json!({
        "project_id": project_id,
        "agent_id": agent_id,
        "name": updated.name,
        "token_status": if rotated { "rotated" } else { "revoked" },
        "registration_token_returned": echo_token,
    });
    if echo_token {
        response["registration_token"] = json!(updated.registration_token);
    }
    // Credentials are private DB state: no archive profile or session binding
    // is changed, and neither the previous nor replacement token is logged.
    serde_json::to_string(&response)
        .map_err(|error| McpError::internal_error(format!("JSON error: {error}")))
}

/// Replace an agent's bearer credential without changing its public profile.
#[tool(
    description = "Rotate an agent's bearer credential without changing its profile, activity, retirement status, or session bindings. Requires the current non-empty registration_token on every transport; neither a pane nor an existing session substitutes for the token. Concurrent use of a stale credential fails closed. The previous token stops authorizing sends, replies, and credential changes. return_registration_token defaults to false: the replacement is persisted but omitted from the result unless explicitly requested. Returns {project_id, agent_id, name, token_status: 'rotated', registration_token_returned}, plus registration_token only when requested. This changes bearer credentials only; existing session ownership and trusted-local tokenless behavior are unchanged. If the replacement is not returned, recovery uses the existing authorized registration/operator path."
)]
pub async fn rotate_agent_token(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    registration_token: String,
    return_registration_token: Option<bool>,
) -> McpResult<String> {
    if registration_token.is_empty() {
        return Err(credential_authentication_error(&agent_name));
    }
    let replacement =
        mcp_agent_mail_core::setup::generate_registration_token().map_err(|error| {
            McpError::internal_error(format!("Credential generation failed: {error}"))
        })?;
    change_agent_token(
        ctx,
        &project_key,
        &agent_name,
        &registration_token,
        Some(replacement),
        return_registration_token.unwrap_or(false),
    )
    .await
}

/// Revoke only the bearer credential, preserving agent history and sessions.
#[tool(
    description = "Revoke an agent's bearer credential without deleting or retiring the identity. Requires its current non-empty registration_token on every transport; neither pane nor session ownership substitutes for that token. The token is cleared atomically, and stale credentials cannot overwrite a concurrent rotation or authorize sends, replies, or further credential changes. Returns {project_id, agent_id, name, token_status: 'revoked', registration_token_returned: false}; no secret is returned. Existing MCP session ownership and the trusted-local tokenless messaging default remain unchanged. Use the existing authorized registration/operator path to issue a new credential after revocation."
)]
pub async fn revoke_agent_token(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    registration_token: String,
) -> McpResult<String> {
    change_agent_token(
        ctx,
        &project_key,
        &agent_name,
        &registration_token,
        None,
        false,
    )
    .await
}

/// Temporarily remove an agent from active routing while preserving history.
#[tool(
    description = "Soft-delete an agent: mark it as retired so it stops accepting new messages while preserving message history. Retired agents are hidden from active agent lists but visible in 'all agents' views.\n\nRust authorization extension: over stdio, authorization requires either the agent registration_token or a tmux pane bound to the agent; over HTTP (am serve-http) the registration_token is required and pane context does not authorize. The token is the `registration_token` field returned by register_agent / create_agent_identity / macro_start_session."
)]
pub async fn retire_agent(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    registration_token: Option<String>,
    pane_id: Option<String>,
    // Absolute socket path of the tmux server `pane_id` belongs to (the first
    // field of the caller's `$TMUX`). Pane ids are only unique per server, so
    // without it a pane id from another server would be looked up on this
    // process's ambient tmux (GH#310). Over HTTP the daemon fills this from the
    // `X-Tmux-Socket` header and ignores any body value; stdio callers may pass
    // it explicitly. Ignored when `pane_id` is absent.
    tmux_socket_path: Option<String>,
    // Transport the call arrived on ("stdio" | "http"). Transport-owned: the
    // HTTP daemon always stamps "http" over whatever the body said; stdio
    // callers omit it. Selects the lifecycle authorization policy — over HTTP
    // the registration_token is required and a bound pane does not authorize.
    call_transport: Option<String>,
) -> McpResult<String> {
    let tmux_socket_path = validated_tmux_socket_path(tmux_socket_path.as_deref())?;
    let transport = validated_call_transport(call_transport.as_deref())?;
    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let agent = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent(
            ctx.cx(),
            &pool,
            project.id.unwrap_or(0),
            &agent_name,
        )
        .await,
    )?;
    let agent = refresh_credential_agent(ctx, &pool, &agent).await?;
    let credential = authenticate_lifecycle_agent(
        &project,
        &agent,
        registration_token.as_deref(),
        pane_id.as_deref(),
        mcp_agent_mail_core::TmuxServer::from_validated(tmux_socket_path.as_deref()),
        transport,
        "retire_agent",
    )?;
    reject_deregistered_lifecycle_transition(ctx, &pool, &agent, "retired").await?;

    let agent_id = agent
        .id
        .ok_or_else(|| McpError::internal_error("Agent row missing id"))?;
    // Preserve the first retirement timestamp across harmless retries.
    let retired_at = agent
        .retired_at
        .unwrap_or_else(mcp_agent_mail_db::now_micros);
    let updated = lifecycle_mutation_result(
        mcp_agent_mail_db::queries::set_agent_retired_at_guarded(
            ctx.cx(),
            &pool,
            agent_id,
            Some(retired_at),
            credential,
        )
        .await,
        &project,
        &agent,
        transport,
        "retire_agent",
    )?;
    let retired_at = updated.retired_at.ok_or_else(|| {
        McpError::internal_error("Agent retirement timestamp missing after commit")
    })?;
    // GH#279: a retired identity no longer belongs to the calling session.
    crate::session_identity::unbind(ctx, agent_id);
    let agent_json = agent_archive_profile_json(&updated, None);
    try_write_agent_profile(&Config::get(), &project.slug, &agent_json);

    serde_json::to_string(&json!({
        "status": "retired",
        "agent_name": updated.name,
        "project_key": project_key,
        "retired_at": micros_to_iso(retired_at),
    }))
    .map_err(|error| McpError::internal_error(format!("JSON error: {error}")))
}

/// Restore a retired agent to active routing.
#[tool(
    description = "Restore a retired agent back to active status. The agent will resume accepting new messages.\n\nRust authorization extension: deregistered agents cannot be unretired. Over stdio, authorization requires either the agent registration_token or a tmux pane bound to the agent; over HTTP (am serve-http) the registration_token is required and pane context does not authorize. The token is the `registration_token` field returned by register_agent / create_agent_identity / macro_start_session."
)]
pub async fn unretire_agent(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    registration_token: Option<String>,
    pane_id: Option<String>,
    // Absolute socket path of the tmux server `pane_id` belongs to (the first
    // field of the caller's `$TMUX`). Pane ids are only unique per server, so
    // without it a pane id from another server would be looked up on this
    // process's ambient tmux (GH#310). Over HTTP the daemon fills this from the
    // `X-Tmux-Socket` header and ignores any body value; stdio callers may pass
    // it explicitly. Ignored when `pane_id` is absent.
    tmux_socket_path: Option<String>,
    // Transport the call arrived on ("stdio" | "http"); see `retire_agent`.
    call_transport: Option<String>,
) -> McpResult<String> {
    let tmux_socket_path = validated_tmux_socket_path(tmux_socket_path.as_deref())?;
    let transport = validated_call_transport(call_transport.as_deref())?;
    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let agent = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent(
            ctx.cx(),
            &pool,
            project.id.unwrap_or(0),
            &agent_name,
        )
        .await,
    )?;
    let agent = refresh_credential_agent(ctx, &pool, &agent).await?;
    let credential = authenticate_lifecycle_agent(
        &project,
        &agent,
        registration_token.as_deref(),
        pane_id.as_deref(),
        mcp_agent_mail_core::TmuxServer::from_validated(tmux_socket_path.as_deref()),
        transport,
        "unretire_agent",
    )?;
    reject_deregistered_lifecycle_transition(ctx, &pool, &agent, "unretired").await?;

    let agent_id = agent
        .id
        .ok_or_else(|| McpError::internal_error("Agent row missing id"))?;
    let updated = lifecycle_mutation_result(
        mcp_agent_mail_db::queries::set_agent_retired_at_guarded(
            ctx.cx(),
            &pool,
            agent_id,
            None,
            credential,
        )
        .await,
        &project,
        &agent,
        transport,
        "unretire_agent",
    )?;
    let agent_json = agent_archive_profile_json(&updated, None);
    try_write_agent_profile(&Config::get(), &project.slug, &agent_json);

    serde_json::to_string(&json!({
        "status": "active",
        "agent_name": updated.name,
        "project_key": project_key,
    }))
    .map_err(|error| McpError::internal_error(format!("JSON error: {error}")))
}

/// Permanently remove an agent from active routing without deleting history.
#[tool(
    description = "Remove an agent from a project. Marks the agent as inactive and removes it from the active roster. Messages from/to the agent are preserved for audit but the agent can no longer send or receive new messages.\n\nRust authorization extension: deregistration also preserves reservations and Git archive history. It is permanent for that identity. Over stdio, authorization requires either the agent registration_token or a tmux pane bound to the agent; over HTTP (am serve-http) the registration_token is required and pane context does not authorize. The token is the `registration_token` field returned by register_agent / create_agent_identity / macro_start_session."
)]
pub async fn deregister_agent(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    registration_token: Option<String>,
    pane_id: Option<String>,
    // Absolute socket path of the tmux server `pane_id` belongs to (the first
    // field of the caller's `$TMUX`). Pane ids are only unique per server, so
    // without it a pane id from another server would be looked up on this
    // process's ambient tmux (GH#310). Over HTTP the daemon fills this from the
    // `X-Tmux-Socket` header and ignores any body value; stdio callers may pass
    // it explicitly. Ignored when `pane_id` is absent.
    tmux_socket_path: Option<String>,
    // Transport the call arrived on ("stdio" | "http"); see `retire_agent`.
    call_transport: Option<String>,
) -> McpResult<String> {
    let tmux_socket_path = validated_tmux_socket_path(tmux_socket_path.as_deref())?;
    let transport = validated_call_transport(call_transport.as_deref())?;
    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let agent = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent(
            ctx.cx(),
            &pool,
            project.id.unwrap_or(0),
            &agent_name,
        )
        .await,
    )?;
    let agent = refresh_credential_agent(ctx, &pool, &agent).await?;
    let credential = authenticate_lifecycle_agent(
        &project,
        &agent,
        registration_token.as_deref(),
        pane_id.as_deref(),
        mcp_agent_mail_core::TmuxServer::from_validated(tmux_socket_path.as_deref()),
        transport,
        "deregister_agent",
    )?;

    let agent_id = agent
        .id
        .ok_or_else(|| McpError::internal_error("Agent row missing id"))?;
    let updated = lifecycle_mutation_result(
        mcp_agent_mail_db::queries::deregister_agent_guarded(
            ctx.cx(),
            &pool,
            agent_id,
            mcp_agent_mail_db::now_micros(),
            credential,
        )
        .await,
        &project,
        &agent,
        transport,
        "deregister_agent",
    )?;
    // GH#279: a deregistered identity no longer belongs to the calling session.
    crate::session_identity::unbind(ctx, agent_id);
    // Read back the ledger timestamp so concurrent/idempotent retries archive
    // the authoritative first deregistration time, never a later candidate.
    let deregistered_at = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent_deregistered_at(ctx.cx(), &pool, agent_id).await,
    )?
    .ok_or_else(|| McpError::internal_error("Deregistration ledger row missing after commit"))?;
    let agent_json = agent_archive_profile_json(&updated, Some(deregistered_at));
    try_write_agent_profile(&Config::get(), &project.slug, &agent_json);

    serde_json::to_string(&json!({
        "status": "deregistered",
        "agent_name": updated.name,
        "project_key": project_key,
        "deregistered_at": micros_to_iso(deregistered_at),
    }))
    .map_err(|error| McpError::internal_error(format!("JSON error: {error}")))
}

/// Validate `attachments_policy` value.
///
/// Returns `true` if the policy is one of the valid values: auto, inline, file, none.
#[must_use]
pub fn is_valid_attachments_policy(policy: &str) -> bool {
    ["auto", "inline", "file", "none"].contains(&policy)
}

/// Look up agent profile with optional recent commits.
///
/// # Parameters
/// - `project_key`: Project human key or slug
/// - `agent_name`: Agent name to look up
/// - `include_recent_commits`: Include bounded recent Git history (default: true)
/// - `commit_limit`: Max commits to include (default: 5)
///
/// # Returns
/// Agent profile with optional commit history
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Return enriched profile details for an agent, optionally including recent archive commits.\n\nDiscovery\n---------\nTo discover available agent names, use: resource://agents/{project_key}\nAgent names are NOT the same as program names or user names.\n\nParameters\n----------\nproject_key : str\n    Project slug or human key.\nagent_name : str\n    Agent name to look up (use resource://agents/{project_key} to discover names).\ninclude_recent_commits : bool\n    If true (the default), include recent commits touching this agent's archive directory. History enrichment has a bounded scan so large archives cannot delay the profile indefinitely.\ncommit_limit : int\n    Maximum number of recent commits to include.\n\nReturns\n-------\ndict\n    Agent profile augmented with { recent_commits: [{hexsha, summary, authored_ts}] } when requested. If a scan budget is reached, recent_commits_truncated is true and older matching commits may exist. Commit traversal starts at HEAD; imported merges or skewed commit clocks do not guarantee global timestamp ordering."
)]
pub async fn whois(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    include_recent_commits: Option<bool>,
    commit_limit: Option<u32>,
) -> McpResult<String> {
    let agent_name =
        mcp_agent_mail_core::models::normalize_agent_name(&agent_name).unwrap_or(agent_name);

    let pool = get_coalescer_bypass_read_db_pool()?;

    let include_commits = include_recent_commits.unwrap_or(true);
    let limit_raw = commit_limit.unwrap_or(5);
    let limit = usize::try_from(limit_raw).unwrap_or(0);

    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    let agent_out =
        mcp_agent_mail_db::queries::get_agent(ctx.cx(), &pool, project_id, &agent_name).await;
    let agent_row = match agent_out {
        asupersync::Outcome::Ok(row) => row,
        asupersync::Outcome::Err(mcp_agent_mail_db::DbError::NotFound { .. }) => {
            // Return a user-friendly error without leaking internal project_id.
            return Err(legacy_tool_error(
                "AGENT_NOT_FOUND",
                &format!(
                    "Agent '{agent_name}' not found in project '{}'",
                    project.slug
                ),
                true,
                serde_json::json!({ "agent_name": agent_name, "project": project.slug }),
            ));
        }
        other => db_outcome_to_mcp_result(other)?,
    };

    // Fetch recent commits from the git archive if requested. Budget exhaustion
    // is explicit so an empty partial scan cannot imply the agent has no history.
    let mut recent_commits_truncated = None;
    let recent_commits = if include_commits && limit > 0 {
        ctx.checkpoint()?;
        let config = &Config::get();
        match mcp_agent_mail_storage::open_archive(config, &project.slug) {
            Ok(Some(archive)) => {
                // Project-relative: get_recent_commits applies the
                // projects/<slug>/ repo prefix itself.
                let path_filter = format!("agents/{}", agent_row.name);
                match mcp_agent_mail_storage::get_recent_commit_history(
                    &archive,
                    limit,
                    Some(&path_filter),
                ) {
                    Ok(history) => {
                        recent_commits_truncated = history.truncated.then_some(true);
                        history
                            .commits
                            .into_iter()
                            .map(|c| CommitInfo {
                                hexsha: c.sha,
                                summary: c.summary,
                                authored_ts: c.date,
                            })
                            .collect()
                    }
                    Err(e) => {
                        tracing::warn!("Failed to get recent commits: {e}");
                        Vec::new()
                    }
                }
            }
            Ok(None) => Vec::new(),
            Err(e) => {
                tracing::warn!("Failed to open archive for commits: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let deregistered_at = if let Some(agent_id) = agent_row.id {
        db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::get_agent_deregistered_at(ctx.cx(), &pool, agent_id).await,
        )?
    } else {
        None
    };

    let response = WhoisResponse {
        agent: AgentResponse {
            id: agent_row.id.unwrap_or(0),
            name: agent_row.name,
            program: agent_row.program,
            model: agent_row.model,
            task_description: agent_row.task_description,
            inception_ts: micros_to_iso(agent_row.inception_ts),
            last_active_ts: micros_to_iso(agent_row.last_active_ts),
            project_id: agent_row.project_id,
            attachments_policy: agent_row.attachments_policy,
            reaper_exempt: agent_row.reaper_exempt != 0,
            capabilities: DEFAULT_AGENT_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            // Never expose registration_token in whois responses
            registration_token: None,
            registration_token_returned: None,
            retired_at: agent_row.retired_at.map(micros_to_iso),
            deregistered_at: deregistered_at.map(micros_to_iso),
        },
        recent_commits,
        recent_commits_truncated,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

/// The pane a `resolve_pane_identity` call is about, and the tmux server it
/// must be resolved on.
///
/// An explicit `pane_id` is looked up on the caller's server
/// (`tmux_socket_path`, GH#310). Without one the pane comes from THIS
/// process's `$TMUX_PANE`, which lives on this process's ambient server, so a
/// caller socket is ignored: consulting it would ask the caller's server
/// about a pane id that was never on it, and a colliding `%N` there would
/// verify the wrong pane. An empty pane means the caller must supply one.
fn pane_request_target<'a>(
    pane_id: Option<&str>,
    tmux_socket_path: Option<&'a str>,
) -> (String, mcp_agent_mail_core::TmuxServer<'a>) {
    pane_id
        .map(str::trim)
        .filter(|pane| !pane.is_empty())
        .map_or_else(
            || {
                (
                    mcp_agent_mail_core::get_composite_tmux_pane_id().unwrap_or_default(),
                    mcp_agent_mail_core::TmuxServer::AMBIENT,
                )
            },
            |pane| {
                (
                    pane.to_string(),
                    mcp_agent_mail_core::TmuxServer::from_validated(tmux_socket_path),
                )
            },
        )
}

fn resolve_identity_from_project_keys(
    project_keys: &[String],
    pane_id: &str,
    tmux_server: mcp_agent_mail_core::TmuxServer<'_>,
) -> Option<(
    String,
    std::path::PathBuf,
    mcp_agent_mail_core::PaneBindingStatus,
)> {
    project_keys.iter().find_map(|project_key| {
        mcp_agent_mail_core::resolve_identity_with_binding_on_server(
            project_key,
            pane_id,
            tmux_server,
        )
    })
}

/// Resolve the agent name for a tmux pane from the canonical identity file.
///
/// # Parameters
/// - `project_key`: Absolute path to the project directory
/// - `pane_id`: Optional tmux pane identifier (reads `$TMUX_PANE` if omitted)
///
/// # Returns
/// The agent name if found, or an error if no identity file exists.
///
/// # Conformance
/// Rust-native.
#[tool(
    description = "Resolve the agent name for a tmux pane from the canonical per-pane identity file.\n\nChecks the following locations in priority order:\n1. Canonical: ~/.config/agent-mail/identity/<project_hash>/<pane_id>\n2. Legacy Claude Code: ~/.claude/agent-mail/identity.<pane_id>\n3. Legacy NTM: /tmp/agent-mail-name.<project_hash>.<pane_id>\n\nEach candidate passes the GH#252 liveness predicate before it is returned: a binding verifiably live in a DIFFERENT pane is never handed out (the lookup reports not-found so the caller mints a fresh identity), a dead binding is adopted and rewritten with the caller pane's facts, and legacy bare-name files resolve under a conservative compatibility rule. The response's `binding` field reports which case applied: \"verified-live\", \"adopted-dead\", or \"legacy-unverified\".\n\nParameters\n----------\nproject_key : str\n    Absolute path to the project directory (used to scope the lookup).\npane_id : Optional[str]\n    Tmux pane identifier (e.g., \"%0\", \"%3\"). If omitted, reads $TMUX_PANE.\ntmux_socket_path : Optional[str]\n    Absolute socket path of the tmux server `pane_id` belongs to (first field of the caller's $TMUX). Pane ids are only unique per server; the HTTP daemon fills this from the X-Tmux-Socket header. Ignored when pane_id is omitted (the $TMUX_PANE fallback is this process's own pane, on its own server).\n\nReturns\n-------\ndict\n    { agent_name, pane_id, identity_path, binding }"
)]
pub async fn resolve_pane_identity(
    ctx: &McpContext,
    project_key: String,
    pane_id: Option<String>,
    // Absolute socket path of the tmux server `pane_id` belongs to (the first
    // field of the caller's `$TMUX`). Pane ids are only unique per server, so
    // without it a pane id from another server would be looked up on this
    // process's ambient tmux (GH#310). Over HTTP the daemon fills this from the
    // `X-Tmux-Socket` header and ignores any body value; stdio callers may pass
    // it explicitly. Ignored when `pane_id` is absent: the `$TMUX_PANE`
    // fallback is this process's own pane, on its own server.
    tmux_socket_path: Option<String>,
) -> McpResult<String> {
    let tmux_socket_path = validated_tmux_socket_path(tmux_socket_path.as_deref())?;
    let (effective_pane, tmux_server) =
        pane_request_target(pane_id.as_deref(), tmux_socket_path.as_deref());

    if effective_pane.is_empty() {
        return Err(legacy_tool_error(
            "MISSING_PANE_ID",
            "No pane_id provided and $TMUX_PANE is not set. \
             Provide pane_id explicitly or run inside a tmux session.",
            true,
            json!({}),
        ));
    }

    let mut project_keys = vec![project_key.clone()];
    if !Path::new(&project_key).is_absolute()
        && let Ok(pool) = get_read_db_pool(ctx.cx()).await
        && let Ok(project) = resolve_project(ctx, &pool, &project_key).await
        && project.human_key != project_key
    {
        project_keys.push(project.human_key);
    }

    let checked_path = mcp_agent_mail_core::canonical_identity_path(
        project_keys.last().unwrap_or(&project_key),
        &effective_pane,
    );

    resolve_identity_from_project_keys(&project_keys, &effective_pane, tmux_server).map_or_else(
        || {
            Err(legacy_tool_error(
                "IDENTITY_NOT_FOUND",
                format!(
                    "No identity file found for pane '{effective_pane}' in project '{project_key}'. \
                     Register an agent first with register_agent or macro_start_session."
                ),
                false,
                json!({
                    "pane_id": effective_pane,
                    "project_key": project_key,
                    "checked_path": checked_path.to_string_lossy(),
                }),
            ))
        },
        |(agent_name, resolved_path, binding)| {
            let response = json!({
                "agent_name": agent_name,
                "pane_id": effective_pane,
                "identity_path": resolved_path.to_string_lossy(),
                "binding": binding.as_str(),
            });
            serde_json::to_string(&response)
                .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
        },
    )
}

/// Clean up stale per-pane identity files for dead tmux panes.
///
/// # Parameters
/// - `project_key`: Optional project key to scope cleanup (cleans all projects if omitted)
///
/// # Returns
/// List of removed file paths.
///
/// # Conformance
/// Rust-native.
#[tool(
    description = "Remove stale per-pane identity files for tmux panes that no longer exist.\n\nQueries tmux for live panes and removes identity files that reference dead panes.\nSafety: does nothing if tmux is not running (to avoid accidentally removing everything).\n\nParameters\n----------\nproject_key : Optional[str]\n    If provided, only clean up identity files for this project.\n    If omitted, clean up across all projects.\n\nReturns\n-------\ndict\n    { removed_count, removed_paths }"
)]
pub async fn cleanup_pane_identities(
    ctx: &McpContext,
    project_key: Option<String>,
) -> McpResult<String> {
    let removed = match project_key {
        None => mcp_agent_mail_core::cleanup_all_stale_identities(),
        Some(key) => {
            // Identity files are keyed by the project's path: resolve a slug to
            // it, as resolve_pane_identity does, or a slug cleans nothing.
            let key = if !Path::new(&key).is_absolute()
                && let Ok(pool) = get_read_db_pool(ctx.cx()).await
                && let Ok(project) = resolve_existing_project(ctx, &pool, &key).await
            {
                project.human_key
            } else {
                key
            };
            mcp_agent_mail_core::cleanup_stale_identities(&key)
        }
    };

    let paths: Vec<String> = removed
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();

    let response = json!({
        "removed_count": removed.len(),
        "removed_paths": paths,
    });

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

/// List all registered agents in a project.
///
/// # Parameters
/// - `project_key`: Project slug or human key
///
/// # Returns
/// Array of agent entries with name, role (program), project scope, registration time, last seen
///
/// # Conformance
/// Rust-native.
/// Hard safety cap on the number of agents `list_agents` will ever return, even
/// when the caller passes no `limit` (GH#154 item 3). Long-lived projects
/// accumulate agents across many short-lived swarms (one reported project
/// reached 1,119 agents / a ~199 KB response, enough to blow the calling
/// agent's context window). The query returns agents ordered most-recently-
/// active first, so capping keeps the useful (recent) agents.
const LIST_AGENTS_DEFAULT_MAX: usize = 250;

#[tool(
    description = "List registered agents in a project, most-recently-active first.\n\nReturns agent name, role (program), model, task description, registration time (inception_ts), and last seen (last_active_ts).\n\nThe result is bounded to avoid blowing the calling agent's context window on long-lived projects that accumulate agents across many short-lived swarms: at most `limit` agents (default 250) are returned, optionally restricted to those active within `active_within_days`.\n\nParameters\n----------\nproject_key : str\n    Project slug or human key.\nlimit : Optional[int]\n    Maximum number of agents to return (most-recently-active first). Defaults to 250; values above 250 are clamped to 250.\nactive_within_days : Optional[int]\n    If provided, only return agents whose last_active_ts is within this many days. Omit to include all agents (subject to limit).\n\nReturns\n-------\nstr (JSON)\n    Array of agent objects with fields: name, program, model, task_description, inception_ts, last_active_ts, contact_policy. Ordered by last_active_ts descending."
)]
pub async fn list_agents(
    ctx: &McpContext,
    project_key: String,
    limit: Option<u32>,
    active_within_days: Option<u32>,
) -> McpResult<String> {
    let pool = get_coalescer_bypass_read_db_pool()?;
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    // Bound the response. A caller-supplied limit is honored but clamped to the
    // safety cap; an omitted limit defaults to the cap.
    let effective_limit = limit
        .map_or(LIST_AGENTS_DEFAULT_MAX, |n| {
            usize::try_from(n).unwrap_or(LIST_AGENTS_DEFAULT_MAX)
        })
        .clamp(1, LIST_AGENTS_DEFAULT_MAX);

    let min_last_active_ts = active_within_days.and_then(|days| {
        let now = mcp_agent_mail_core::timestamps::now_micros();
        let window_us = i64::from(days)
            .checked_mul(86_400)?
            .checked_mul(1_000_000)?;
        Some(now.saturating_sub(window_us))
    });

    let agents = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_active_agents_bounded(
            ctx.cx(),
            &pool,
            project_id,
            min_last_active_ts,
            Some(effective_limit),
        )
        .await,
    )?;

    let entries: Vec<serde_json::Value> = agents
        .into_iter()
        .map(|a| {
            json!({
                "name": a.name,
                "program": a.program,
                "model": a.model,
                "task_description": a.task_description,
                "inception_ts": micros_to_iso(a.inception_ts),
                "last_active_ts": micros_to_iso(a.last_active_ts),
                "contact_policy": a.contact_policy,
            })
        })
        .collect();

    serde_json::to_string(&entries)
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use asupersync::Cx;
    use asupersync::runtime::RuntimeBuilder;
    use fastmcp::McpContext;
    use mcp_agent_mail_core::config::with_process_env_overrides_for_test;
    use std::path::PathBuf;

    thread_local! {
        // Schedule a real competing registration after the actual preflight
        // read. The callback is removed before it runs and does not exist in
        // production builds; neither DB outcomes nor ownership are substituted.
        static REGISTRATION_PREFLIGHT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_registration_preflight() {
        if let Some(hook) = REGISTRATION_PREFLIGHT_HOOK.with_borrow_mut(Option::take) {
            hook();
        }
    }

    struct RegistrationPreflightHook;

    impl RegistrationPreflightHook {
        fn install(hook: impl FnOnce() + 'static) -> Self {
            REGISTRATION_PREFLIGHT_HOOK.with_borrow_mut(|slot| {
                assert!(
                    slot.is_none(),
                    "registration scheduling hook already installed"
                );
                *slot = Some(Box::new(hook));
            });
            Self
        }
    }

    impl Drop for RegistrationPreflightHook {
        fn drop(&mut self) {
            REGISTRATION_PREFLIGHT_HOOK.with_borrow_mut(|slot| *slot = None);
        }
    }

    async fn register_race_agent(
        ctx: &McpContext,
        project: &str,
        name: &str,
        program: &str,
        token_policy: TokenPolicy,
    ) -> McpResult<String> {
        register_agent_with_token_policy(
            ctx,
            project.to_string(),
            program.to_string(),
            "test-model".to_string(),
            Some(name.to_string()),
            None,
            None,
            Some(true),
            None,
            None,
            None,
            token_policy,
            true,
        )
        .await
    }

    #[test]
    fn registration_rechecks_incarnation_after_the_session_preflight() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        crate::test_support::with_isolated_mailbox(
            &LOCK,
            "registration incarnation race",
            &[("MESSAGING_SESSION_IDENTITY", "true"), ("TMUX_PANE", "")],
            |_| {
                Config::reset_cached();
                let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                runtime.block_on(async {
                    let cx = Cx::current().expect("runtime context");
                    let owner =
                        McpContext::with_state(cx.clone(), 1, fastmcp_core::SessionState::new());
                    let project = "/registration-incarnation-race";
                    ensure_project(&owner, project.to_string(), None)
                        .await
                        .expect("project");
                    let created: serde_json::Value = serde_json::from_str(
                        &register_race_agent(
                            &owner,
                            project,
                            "BlueLake",
                            "original-program",
                            TokenPolicy::Rotate,
                        )
                        .await
                        .expect("original registration"),
                    )
                    .expect("registration JSON");
                    let agent_id = created["id"].as_i64().unwrap();
                    let pool = get_db_pool().expect("pool");
                    let original =
                        mcp_agent_mail_db::queries::get_agent_by_id_fresh(&cx, &pool, agent_id)
                            .await
                            .into_result()
                            .expect("original identity");
                    let replacement_inception = original.inception_ts + 1;
                    let hook = RegistrationPreflightHook::install(move || {
                        std::thread::spawn(move || {
                            let runtime =
                                RuntimeBuilder::current_thread().build().expect("runtime");
                            runtime.block_on(async {
                                let cx = Cx::current().expect("competing context");
                                let pool = get_db_pool().expect("competing pool");
                                let conn =
                                    pool.acquire(&cx).await.into_result().expect("connection");
                                conn.execute_sync(
                                    "UPDATE agents SET inception_ts = ? WHERE id = ?",
                                    &[
                                        mcp_agent_mail_db::sqlmodel::Value::BigInt(
                                            replacement_inception,
                                        ),
                                        mcp_agent_mail_db::sqlmodel::Value::BigInt(agent_id),
                                    ],
                                )
                                .expect("replace incarnation after authorization");
                            });
                        })
                        .join()
                        .expect("replacement completed");
                    });
                    let error = register_race_agent(
                        &owner,
                        project,
                        "BlueLake",
                        "must-not-persist",
                        TokenPolicy::Rotate,
                    )
                    .await
                    .expect_err("writer admission must reject the replaced identity");
                    drop(hook);
                    assert_eq!(
                        crate::tool_error_code(&error),
                        Some("SESSION_IDENTITY_MISMATCH")
                    );
                    let current =
                        mcp_agent_mail_db::queries::get_agent_by_id_fresh(&cx, &pool, agent_id)
                            .await
                            .into_result()
                            .expect("replacement identity");
                    let expected = mcp_agent_mail_db::AgentRow {
                        inception_ts: replacement_inception,
                        ..original
                    };
                    assert_eq!(
                        serde_json::to_value(&current).unwrap(),
                        serde_json::to_value(expected).unwrap()
                    );
                    assert!(!crate::session_identity::holds(&owner, &current));
                });
            },
        );
    }

    #[test]
    fn registration_race_never_binds_the_other_registrants_identity() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        crate::test_support::with_isolated_mailbox(
            &LOCK,
            "registration ownership race",
            &[("MESSAGING_SESSION_IDENTITY", "true"), ("TMUX_PANE", "")],
            |_| {
                Config::reset_cached();
                let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                runtime.block_on(async {
                    let cx = Cx::current().expect("runtime context");
                    for policy in [TokenPolicy::Rotate, TokenPolicy::KeepExisting] {
                        for already_bound in [false, true] {
                            let project = format!("/registration-race-{policy:?}-{already_bound}");
                            let contender = McpContext::with_state(
                                cx.clone(),
                                1,
                                fastmcp_core::SessionState::new(),
                            );
                            ensure_project(&contender, project.clone(), None)
                                .await
                                .expect("project");
                            if already_bound {
                                register_race_agent(
                                    &contender,
                                    &project,
                                    "BlueLake",
                                    "owner",
                                    TokenPolicy::Rotate,
                                )
                                .await
                                .expect("contender's own identity");
                            }
                            let before_bindings =
                                crate::session_identity::session_bindings(&contender);
                            let winner_state = fastmcp_core::SessionState::new();
                            let winner_row = std::sync::Arc::new(std::sync::Mutex::new(None));
                            let published_row = std::sync::Arc::clone(&winner_row);
                            let raced_project = project.clone();
                            let raced_state = winner_state.clone();
                            let hook = RegistrationPreflightHook::install(move || {
                                // The first call has observed absence. A second
                                // session now wins through the ordinary tool and
                                // commits before the first attempts its create.
                                let row = std::thread::spawn(move || {
                                    let runtime = RuntimeBuilder::current_thread()
                                        .build()
                                        .expect("competing runtime");
                                    runtime.block_on(async move {
                                        let cx = Cx::current().expect("competing context");
                                        let ctx =
                                            McpContext::with_state(cx.clone(), 2, raced_state);
                                        let response: serde_json::Value = serde_json::from_str(
                                            &register_race_agent(
                                                &ctx,
                                                &raced_project,
                                                "PurpleHill",
                                                "winner",
                                                TokenPolicy::Rotate,
                                            )
                                            .await
                                            .expect("competing registration"),
                                        )
                                        .expect("competing JSON");
                                        let pool = get_db_pool().expect("live pool");
                                        mcp_agent_mail_db::queries::get_agent_by_id_fresh(
                                            &cx,
                                            &pool,
                                            response["id"].as_i64().expect("winning agent id"),
                                        )
                                        .await
                                        .into_result()
                                        .expect("winning row")
                                    })
                                })
                                .join()
                                .expect("competing registration completed");
                                *published_row.lock().unwrap() = Some(row);
                            });
                            let result = register_race_agent(
                                &contender,
                                &project,
                                "PurpleHill",
                                "contender",
                                policy,
                            )
                            .await;
                            drop(hook);
                            let original = winner_row.lock().unwrap().take().expect("race ran");
                            let pool = get_db_pool().expect("live pool");
                            let current = mcp_agent_mail_db::queries::get_agent_by_id_fresh(
                                &cx,
                                &pool,
                                original.id.expect("winning agent id"),
                            )
                            .await
                            .into_result()
                            .expect("current winning row");
                            if already_bound {
                                let error =
                                    result.expect_err("constrained session cannot upsert peer");
                                assert_eq!(
                                    crate::tool_error_code(&error),
                                    Some("SESSION_IDENTITY_MISMATCH")
                                );
                                assert_eq!(
                                    serde_json::to_value(&current).expect("current row JSON"),
                                    serde_json::to_value(&original).expect("winning row JSON"),
                                    "refusal must preserve the winning profile and token"
                                );
                            } else {
                                let response: serde_json::Value = serde_json::from_str(
                                    &result.expect("unbound trusted-local update remains allowed"),
                                )
                                .expect("registration JSON");
                                assert_eq!(current.program, "contender");
                                if policy == TokenPolicy::KeepExisting {
                                    assert_eq!(
                                        current.registration_token,
                                        original.registration_token
                                    );
                                    assert!(response["registration_token"].is_null());
                                }
                            }
                            assert_eq!(
                                crate::session_identity::session_bindings(&contender),
                                before_bindings,
                                "losing the insert race must never establish a binding"
                            );
                            assert!(!crate::session_identity::holds(&contender, &current));
                            let winner = McpContext::with_state(cx.clone(), 3, winner_state);
                            assert!(crate::session_identity::holds(&winner, &current));
                        }
                    }
                });
            },
        );
    }

    /// All-green decomposed verdicts, for response-serialization tests that
    /// don't exercise the rollup logic.
    fn green_test_verdicts() -> HealthVerdicts {
        let g = |critical: bool| {
            HealthVerdict::new(mcp_agent_mail_core::HealthLevel::Green, critical, "ok")
        };
        HealthVerdicts {
            transport_health: g(true),
            db_health: g(true),
            write_health: g(true),
            semantic_readiness: g(false),
            archive_db_parity: g(true),
            doctor_readiness: g(false),
            integrity_check: g(true),
        }
    }

    fn healthy_integrity_metrics() -> mcp_agent_mail_db::IntegrityMetrics {
        mcp_agent_mail_db::IntegrityMetrics {
            last_ok_ts: 1,
            last_check_ts: 1,
            last_full_check_ts: 1,
            last_check_kind: Some(mcp_agent_mail_db::CheckKind::Full),
            last_check_outcome: mcp_agent_mail_db::IntegrityCheckOutcome::Passed,
            last_full_check_outcome: mcp_agent_mail_db::IntegrityCheckOutcome::Passed,
            checks_total: 1,
            failures_total: 0,
            failures_since_last_ok: 0,
            never_written_orphan_pages: 0,
        }
    }

    fn test_timeout_diagnostics() -> TimeoutDiagnosticsResponse {
        TimeoutDiagnosticsResponse {
            client_deadline_ms: 30_000,
            coalescer_degraded_p99_bound_ms: 15_000,
            contended_path: "no_monitored_stage_exceeded_budget".into(),
            stage_exceeded_client_deadline: false,
            p99_window_secs: mcp_agent_mail_core::metrics::RECENT_WINDOW_SECS,
            pool_acquire_p99_ms: 0,
            database_write_p99_ms: 0,
            archive_wbq_p99_ms: 0,
            archive_commit_queue_p99_ms: 0,
            git_commit_p99_ms: 0,
            blocking_dispatch_inflight: 0,
            blocking_dispatch_zombies: 0,
            blocking_dispatch_timeouts_total: 0,
        }
    }

    // ── PR #310 follow-up: per-transport lifecycle authorization ──────────

    use mcp_agent_mail_core::{CallTransport, LifecycleAuthPolicy};
    use std::cell::Cell;

    const STORED: Option<&str> = Some("tok-BlueLake");

    /// A pane probe that records whether it ran and answers `bound`.
    fn pane_probe(bound: bool) -> (std::rc::Rc<Cell<bool>>, impl FnOnce() -> bool) {
        let probed = std::rc::Rc::new(Cell::new(false));
        let flag = std::rc::Rc::clone(&probed);
        (probed, move || {
            flag.set(true);
            bound
        })
    }

    #[test]
    fn lifecycle_http_pane_match_without_token_is_refused_without_probing() {
        let policy = LifecycleAuthPolicy::for_transport(CallTransport::Http);
        let (probed, probe) = pane_probe(true);
        assert_eq!(
            lifecycle_auth_decision(policy, None, STORED, probe),
            Err(LifecycleAuthRefusal::TokenRequired)
        );
        assert!(
            !probed.get(),
            "HTTP without a token must not spawn a tmux probe"
        );
        // An empty token is the same as no token.
        let (probed, probe) = pane_probe(true);
        assert_eq!(
            lifecycle_auth_decision(policy, Some(""), STORED, probe),
            Err(LifecycleAuthRefusal::TokenRequired)
        );
        assert!(!probed.get());
    }

    #[test]
    fn lifecycle_http_valid_token_is_allowed() {
        let policy = LifecycleAuthPolicy::for_transport(CallTransport::Http);
        let (probed, probe) = pane_probe(false);
        assert_eq!(
            lifecycle_auth_decision(policy, STORED, STORED, probe),
            Ok(())
        );
        assert!(!probed.get(), "a matching token never needs the pane");
    }

    #[test]
    fn lifecycle_stdio_pane_match_is_still_allowed() {
        let policy = LifecycleAuthPolicy::for_transport(CallTransport::Stdio);
        let (probed, probe) = pane_probe(true);
        assert_eq!(lifecycle_auth_decision(policy, None, STORED, probe), Ok(()));
        assert!(probed.get(), "stdio without a token consults the pane");

        let (_, probe) = pane_probe(false);
        assert_eq!(
            lifecycle_auth_decision(policy, None, STORED, probe),
            Err(LifecycleAuthRefusal::NoBoundPane)
        );
    }

    #[test]
    fn lifecycle_wrong_token_never_falls_back_to_pane_on_any_transport() {
        for transport in [CallTransport::Stdio, CallTransport::Http] {
            let policy = LifecycleAuthPolicy::for_transport(transport);
            let (probed, probe) = pane_probe(true);
            assert_eq!(
                lifecycle_auth_decision(policy, Some("tok-Stolen"), STORED, probe),
                Err(LifecycleAuthRefusal::TokenMismatch),
                "{transport}"
            );
            assert!(
                !probed.get(),
                "{transport}: a wrong token is loud, not a pane fallback"
            );
        }
        // An agent without a stored token cannot be authorized by any token.
        let policy = LifecycleAuthPolicy::for_transport(CallTransport::Stdio);
        let (_, probe) = pane_probe(true);
        assert_eq!(
            lifecycle_auth_decision(policy, Some("tok-any"), None, probe),
            Err(LifecycleAuthRefusal::TokenMismatch)
        );
    }

    fn lifecycle_auth_fixture() -> (mcp_agent_mail_db::ProjectRow, mcp_agent_mail_db::AgentRow) {
        (
            mcp_agent_mail_db::ProjectRow {
                id: Some(7),
                slug: "lifecycle-proof".to_string(),
                human_key: "/tmp/lifecycle-proof".to_string(),
                created_at: 0,
            },
            mcp_agent_mail_db::AgentRow {
                id: Some(23),
                project_id: 7,
                name: "BlueLake".to_string(),
                registration_token: Some("lifecycle-current-secret".to_string()),
                ..Default::default()
            },
        )
    }

    #[test]
    fn lifecycle_preflight_retains_supplied_bearer_on_every_transport() {
        let (project, agent) = lifecycle_auth_fixture();
        let token = agent.registration_token.as_deref().unwrap();
        for transport in [CallTransport::Stdio, CallTransport::Http] {
            let proof = authenticate_lifecycle_agent(
                &project,
                &agent,
                Some(token),
                Some("%23"),
                mcp_agent_mail_core::TmuxServer::from_validated(None),
                transport,
                "retire_agent",
            )
            .expect("current bearer authorizes preflight")
            .expect("bearer authority must reach the mutation transaction");
            assert_eq!(proof.project_id, agent.project_id);
            assert_eq!(proof.agent_name, agent.name);
            assert_eq!(proof.registration_token, token);

            let Err(error) = authenticate_lifecycle_agent(
                &project,
                &agent,
                Some("lifecycle-stale-secret"),
                Some("%23"),
                mcp_agent_mail_core::TmuxServer::from_validated(None),
                transport,
                "retire_agent",
            ) else {
                panic!("a stale supplied bearer must not become trusted pane authority");
            };
            assert_eq!(
                error.data.as_ref().unwrap()["error"]["data"]["reason"],
                "token_mismatch"
            );
            assert!(!error.message.contains(token));
            assert!(!error.message.contains("lifecycle-stale-secret"));
        }

        for token in [None, Some("")] {
            let Err(error) = authenticate_lifecycle_agent(
                &project,
                &agent,
                token,
                Some("%23"),
                mcp_agent_mail_core::TmuxServer::from_validated(None),
                CallTransport::Http,
                "retire_agent",
            ) else {
                panic!("HTTP pane context cannot provide missing bearer authority");
            };
            assert_eq!(
                error.data.as_ref().unwrap()["error"]["data"]["reason"],
                "token_required"
            );
        }
    }

    #[test]
    fn lifecycle_transaction_refusals_preserve_auth_contract_without_secrets() {
        let (project, agent) = lifecycle_auth_fixture();
        for transport in [CallTransport::Stdio, CallTransport::Http] {
            for action in ["retire_agent", "unretire_agent", "deregister_agent"] {
                for field in ["agent_credential_mismatch", "agent_credential_unavailable"] {
                    let error = lifecycle_mutation_result(
                        Outcome::Err(mcp_agent_mail_db::DbError::invalid(
                            field,
                            "private detail: lifecycle-current-secret lifecycle-stale-secret",
                        )),
                        &project,
                        &agent,
                        transport,
                        action,
                    )
                    .expect_err("a transaction refusal must remain an authorization error");
                    let data = error.data.as_ref().expect("structured auth refusal");
                    assert_eq!(data["error"]["type"], "AUTHENTICATION_REQUIRED");
                    assert_eq!(data["error"]["data"]["reason"], "token_mismatch");
                    assert_eq!(data["error"]["data"]["transport"], transport.as_str());
                    assert_eq!(data["error"]["data"]["token_param"], "registration_token");
                    assert!(error.message.contains(action));
                    for secret in ["lifecycle-current-secret", "lifecycle-stale-secret"] {
                        assert!(!error.message.contains(secret));
                        assert!(!data.to_string().contains(secret));
                    }
                }
            }
        }
    }

    #[test]
    fn validated_call_transport_defaults_to_stdio_and_rejects_unknown_values() {
        assert_eq!(
            validated_call_transport(None).expect("absent"),
            CallTransport::Stdio
        );
        assert_eq!(
            validated_call_transport(Some("  ")).expect("blank"),
            CallTransport::Stdio
        );
        assert_eq!(
            validated_call_transport(Some("http")).expect("http"),
            CallTransport::Http
        );
        assert_eq!(
            validated_call_transport(Some(" STDIO ")).expect("stdio"),
            CallTransport::Stdio
        );
        let err = validated_call_transport(Some("sse")).expect_err("unknown transport");
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
        assert_eq!(data["error"]["data"]["field"], "call_transport");
        assert!(err.message.contains("call_transport"), "{}", err.message);
    }

    // ── C1 (br-bvq1x.3.1): decomposed verdicts + strict roll-up ──────────

    fn semantic(status: &str, detail: &str) -> SemanticReadinessResponse {
        SemanticReadinessResponse {
            status: status.into(),
            detail: detail.into(),
            archive_message_gap: None,
        }
    }

    #[test]
    fn classify_semantic_failure_routes_to_subsystems() {
        assert_eq!(
            classify_semantic_failure("ok", "aligned"),
            SemanticVerdictKind::Ok
        );
        assert_eq!(
            classify_semantic_failure("warn", "lock"),
            SemanticVerdictKind::Warn
        );
        assert_eq!(
            classify_semantic_failure(
                "fail",
                "sqlite schema missing required health_check tables: agents"
            ),
            SemanticVerdictKind::SchemaMissing
        );
        assert_eq!(
            classify_semantic_failure(
                "fail",
                "archive inventory is ahead of the sqlite index (...)"
            ),
            SemanticVerdictKind::ArchiveParity
        );
        assert_eq!(
            classify_semantic_failure(
                "fail",
                "sqlite connectivity probe failed during health_check: disk I/O error"
            ),
            SemanticVerdictKind::DbConnectivity
        );
    }

    #[test]
    fn rollup_takes_worst_critical_and_ignores_noncritical() {
        use mcp_agent_mail_core::HealthLevel;
        let mut v = green_test_verdicts();
        // A non-critical yellow must NOT move the roll-up.
        v.doctor_readiness = HealthVerdict::new(HealthLevel::Yellow, false, "missing");
        assert_eq!(v.rollup_level(), HealthLevel::Green);
        // A critical red drives the roll-up to red.
        v.db_health = HealthVerdict::new(HealthLevel::Red, true, "down");
        assert_eq!(v.rollup_level(), HealthLevel::Red);
        // Failing names are worst-first and exclude the green verdicts.
        let names = v.failing_names();
        assert_eq!(names.first().map(String::as_str), Some("db_health"));
        assert!(names.contains(&"doctor_readiness".to_string()));
        assert!(!names.contains(&"write_health".to_string()));
    }

    #[test]
    fn failed_full_integrity_evidence_stays_red_after_a_quick_pass() {
        let mut metrics = healthy_integrity_metrics();
        metrics.last_full_check_ts = 100;
        metrics.last_full_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Failed;
        metrics.last_check_ts = 200;
        metrics.last_check_kind = Some(mcp_agent_mail_db::CheckKind::Quick);
        metrics.last_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Passed;

        let verdict = integrity_health_verdict(&Config::default(), &metrics, 0);
        assert_eq!(verdict.status, "red");
        assert!(verdict.critical);
        assert!(verdict.detail.contains("later quick check cannot clear it"));

        metrics.last_full_check_ts = 300;
        metrics.last_full_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Passed;
        metrics.last_check_ts = 300;
        metrics.last_check_kind = Some(mcp_agent_mail_db::CheckKind::Full);
        let repaired = integrity_health_verdict(&Config::default(), &metrics, 0);
        assert_eq!(repaired.status, "green");
    }

    /// GH#291: an accepted full check that carries proven never-written
    /// orphan pages is an advisory, never a critical verdict.
    #[test]
    fn never_written_orphan_pages_are_a_non_critical_yellow_advisory() {
        let mut metrics = healthy_integrity_metrics();
        metrics.never_written_orphan_pages = 425;

        let verdict = integrity_health_verdict(&Config::default(), &metrics, 0);
        assert_eq!(verdict.status, "yellow");
        assert!(!verdict.critical, "leaked space must not gate the roll-up");
        assert!(verdict.detail.contains("425 never-written orphan page(s)"));
        assert!(verdict.detail.contains("not data damage"));

        // A failed full check outranks the advisory.
        metrics.last_full_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Failed;
        let failed = integrity_health_verdict(&Config::default(), &metrics, 0);
        assert_eq!(failed.status, "red");
        assert!(failed.critical);
    }

    #[test]
    fn missing_full_integrity_evidence_is_critical_yellow() {
        let mut metrics = healthy_integrity_metrics();
        metrics.last_full_check_ts = 0;
        metrics.last_full_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Unknown;
        metrics.last_check_kind = Some(mcp_agent_mail_db::CheckKind::Quick);

        let verdict = integrity_health_verdict(&Config::default(), &metrics, 0);
        assert_eq!(verdict.status, "yellow");
        assert!(verdict.critical);
    }

    #[test]
    fn skipped_startup_health_reports_schedule_then_full_success_then_failure() {
        let mut config = Config {
            integrity_check_on_startup: false,
            ..Config::default()
        };
        let mut metrics = healthy_integrity_metrics();
        metrics.last_full_check_ts = 0;
        metrics.last_full_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Unknown;
        metrics.last_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Unknown;
        let due = u64::try_from(mcp_agent_mail_db::now_micros()).unwrap() + 300_000_000;
        let waiting = integrity_health_verdict(&config, &metrics, due);
        assert_eq!(waiting.status, "yellow");
        assert!(waiting.critical);
        assert!(
            waiting
                .detail
                .contains("skipped by configuration (INTEGRITY_CHECK_ON_STARTUP=false)")
        );
        assert!(waiting.detail.contains(&format!(
            "first periodic check due at {}",
            mcp_agent_mail_db::micros_to_iso(i64::try_from(due).unwrap())
        )));
        let unavailable = integrity_health_verdict(&config, &metrics, 0);
        assert!(unavailable.detail.contains("has not been scheduled"));

        metrics = healthy_integrity_metrics();
        assert_eq!(
            integrity_health_verdict(&config, &metrics, due).status,
            "green"
        );
        config.integrity_guard_enabled = false;
        let disabled = integrity_health_verdict(&config, &metrics, 0);
        assert_eq!(disabled.status, "yellow");
        assert!(disabled.detail.contains("INTEGRITY_GUARD_ENABLED=false"));

        metrics.last_full_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Failed;
        assert_eq!(integrity_health_verdict(&config, &metrics, 0).status, "red");
        metrics.last_full_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Unknown;
        metrics.last_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Failed;
        assert_eq!(integrity_health_verdict(&config, &metrics, 0).status, "red");
        metrics.last_check_outcome = mcp_agent_mail_db::IntegrityCheckOutcome::Unknown;
        config.integrity_guard_enabled = true;
        config.integrity_check_interval_hours = 0;
        let no_full_checks = integrity_health_verdict(&config, &metrics, due);
        assert_eq!(no_full_checks.status, "yellow");
        assert!(
            no_full_checks
                .detail
                .contains("INTEGRITY_CHECK_INTERVAL_HOURS=0")
        );
    }

    #[test]
    fn missing_tables_makes_write_health_red_and_names_it() {
        let config = Config::from_env();
        let verdicts = compute_health_verdicts(
            &config,
            true,
            &semantic(
                "fail",
                "sqlite schema missing required health_check tables: agents, messages",
            ),
            &healthy_integrity_metrics(),
            None,
            false,
        );
        assert_eq!(verdicts.write_health.status, "red");
        assert!(verdicts.write_health.critical);
        assert_eq!(
            verdicts.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Red
        );
        assert!(
            verdicts
                .failing_names()
                .contains(&"write_health".to_string())
        );
    }

    #[test]
    fn connectivity_failure_makes_db_health_red() {
        let config = Config::from_env();
        let verdicts = compute_health_verdicts(
            &config,
            true,
            &semantic(
                "fail",
                "sqlite connectivity probe failed during health_check: file is not a database",
            ),
            &healthy_integrity_metrics(),
            None,
            false,
        );
        assert_eq!(verdicts.db_health.status, "red");
        assert_eq!(
            verdicts.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Red
        );
    }

    #[test]
    fn archive_ahead_makes_parity_red() {
        let config = Config::from_env();
        let verdicts = compute_health_verdicts(
            &config,
            true,
            &semantic(
                "fail",
                "archive inventory is ahead of the sqlite index (archive projects=2 ...)",
            ),
            &healthy_integrity_metrics(),
            None,
            false,
        );
        assert_eq!(verdicts.archive_db_parity.status, "red");
        assert_eq!(
            verdicts.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Red
        );
    }

    #[test]
    fn pool_bootstrap_failure_makes_db_health_red() {
        let config = Config::from_env();
        let verdicts = compute_health_verdicts(
            &config,
            false,
            &semantic("fail", "database pool bootstrap failed"),
            &healthy_integrity_metrics(),
            None,
            false,
        );
        assert_eq!(verdicts.db_health.status, "red");
        assert_eq!(
            verdicts.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Red
        );
    }

    #[test]
    fn all_healthy_rolls_up_green() {
        let config = Config::from_env();
        let verdicts = compute_health_verdicts(
            &config,
            true,
            &semantic("ok", "aligned"),
            &healthy_integrity_metrics(),
            None,
            false,
        );
        assert_eq!(verdicts.db_health.status, "green");
        assert_eq!(verdicts.write_health.status, "green");
        assert_eq!(verdicts.transport_health.status, "green");
        assert_eq!(verdicts.archive_db_parity.status, "green");
        assert_eq!(
            verdicts.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Green
        );
        assert!(
            verdicts.failing_names().is_empty()
                || !verdicts.failing_names().contains(&"db_health".to_string())
        );
    }

    #[test]
    fn archive_parity_tracks_drain_and_inventory_convergence() {
        let mut observation = semantic("ok", "archive messages=1, db messages=3");
        observation.archive_message_gap = Some(2);
        let pending = mcp_agent_mail_storage::ArchiveLagSnapshot {
            wbq_inflight_execution_us: 1,
            ..Default::default()
        };
        let live = archive_parity_health_verdict(
            &observation,
            SemanticVerdictKind::Ok,
            None,
            archive_writes_pending(&pending),
        );
        assert_eq!(live.status, "green");
        assert!(live.detail.contains(&observation.detail));

        let idle =
            archive_parity_health_verdict(&observation, SemanticVerdictKind::Ok, None, false);
        assert_eq!(idle.status, "yellow");
        assert!(idle.critical);
        assert!(idle.detail.contains("by 2 message(s)"));
        assert!(idle.detail.contains("convergence is unverified"));

        let stalled = archive_parity_health_verdict(
            &observation,
            SemanticVerdictKind::Ok,
            Some("no completed op for 900000 ms"),
            true,
        );
        assert_eq!(stalled.status, "red");
        assert!(stalled.critical);
        assert!(stalled.detail.contains("drain stalled"));

        observation.archive_message_gap = Some(0);
        observation.detail = "Archive and sqlite inventory are aligned".into();
        let converged =
            archive_parity_health_verdict(&observation, SemanticVerdictKind::Ok, None, false);
        assert_eq!(converged.status, "green");

        let ahead = semantic("fail", "archive inventory is ahead of the sqlite index");
        let unsafe_index = archive_parity_health_verdict(
            &ahead,
            classify_semantic_failure(&ahead.status, &ahead.detail),
            Some("drain stalled"),
            true,
        );
        assert_eq!(unsafe_index.status, "red");
        assert_eq!(unsafe_index.detail, ahead.detail);
    }

    fn gap_mailbox(database: &str, archive: &str) -> ArchiveGapMailbox {
        ArchiveGapMailbox {
            database_url: database.to_string(),
            storage_root: PathBuf::from(archive),
        }
    }

    fn gap_generation(token: &str) -> ArchiveGapGeneration {
        ArchiveGapGeneration {
            token: token.to_string(),
            #[cfg(unix)]
            device: 1,
            #[cfg(unix)]
            inode: 1,
        }
    }

    #[test]
    fn archive_gap_unknown_queue_pauses_age_without_forgetting_prior_failure() {
        let start = std::time::Instant::now();
        let generation = gap_generation("generation-a");
        let mailbox = || gap_mailbox("database", "archive");
        let mut tracker = ArchiveGapTracker::default();
        assert_eq!(
            tracker.observe_unknown_queue(&mailbox(), Some(&generation), Some(3), start),
            None,
        );
        assert_eq!(
            tracker.observe(mailbox(), Some(&generation), Some(3), false, start),
            Some(std::time::Duration::ZERO),
        );
        let critical_at = start + ARCHIVE_GAP_CRITICAL_AGE;
        assert_eq!(
            tracker.observe(mailbox(), Some(&generation), Some(3), false, critical_at),
            Some(ARCHIVE_GAP_CRITICAL_AGE),
        );
        let day = std::time::Duration::from_hours(24);
        for (elapsed, source, gap) in [
            (day, Some(&generation), Some(3)),
            (day * 2, None, None),
            (day * 3, Some(&generation), Some(4)),
        ] {
            let age = tracker.observe_unknown_queue(&mailbox(), source, gap, start + elapsed);
            assert_eq!(age, Some(ARCHIVE_GAP_CRITICAL_AGE));
            let mut verdicts = compute_health_verdicts(
                &Config::from_env(),
                true,
                &semantic("ok", "queue evidence unavailable"),
                &healthy_integrity_metrics(),
                None,
                true,
            );
            apply_archive_sample_unavailable(&mut verdicts, "archive_backlog.queue", age);
            assert_eq!(verdicts.archive_db_parity.status, "red");
            assert!(verdicts.archive_db_parity.detail.contains("last confirmed"));
            assert!(verdicts.archive_db_parity.detail.contains("paused"));
        }
        let resumed_at = start + day * 4;
        assert_eq!(
            tracker.observe(mailbox(), Some(&generation), Some(4), false, resumed_at),
            Some(ARCHIVE_GAP_CRITICAL_AGE),
        );
        let second = std::time::Duration::from_secs(1);
        assert_eq!(
            tracker.observe(
                mailbox(),
                Some(&generation),
                Some(4),
                false,
                resumed_at + second
            ),
            Some(ARCHIVE_GAP_CRITICAL_AGE + second),
        );
        // Authoritative progress, convergence and source replacement each
        // clear a prior failure even when the queue cannot be sampled.
        let replacement = gap_generation("generation-b");
        for (source, gap) in [(&generation, 3), (&generation, 0), (&replacement, 4)] {
            assert_eq!(
                tracker.observe_unknown_queue(
                    &mailbox(),
                    Some(source),
                    Some(gap),
                    resumed_at + second,
                ),
                None,
            );
            assert!(tracker.observations.is_empty());
            let _ = tracker.observe(mailbox(), Some(&generation), Some(4), false, resumed_at);
        }
        assert_eq!(
            tracker
                .observe_unknown_queue(&mailbox(), Some(&generation), Some(4), resumed_at + day,),
            Some(std::time::Duration::ZERO),
        );
    }

    #[test]
    fn archive_gap_age_resets_on_progress_and_convergence() {
        let start = std::time::Instant::now();
        let generation = gap_generation("generation-a");
        let mut tracker = ArchiveGapTracker::default();
        for (elapsed, gap, age) in [(0, 20, 0), (300, 21, 300), (600, 19, 0), (900, 19, 300)] {
            assert_eq!(
                tracker.observe(
                    gap_mailbox("database", "archive"),
                    Some(&generation),
                    Some(gap),
                    false,
                    start + std::time::Duration::from_secs(elapsed),
                ),
                Some(std::time::Duration::from_secs(age)),
            );
        }
        assert_eq!(
            tracker.observe(
                gap_mailbox("database", "archive"),
                Some(&generation),
                Some(0),
                false,
                start + ARCHIVE_GAP_CRITICAL_AGE,
            ),
            None,
        );
        assert!(tracker.observations.is_empty());
        assert_eq!(
            tracker.observe(
                gap_mailbox("database", "archive"),
                Some(&generation),
                Some(19),
                false,
                start + ARCHIVE_GAP_CRITICAL_AGE,
            ),
            Some(std::time::Duration::ZERO),
        );
    }

    #[test]
    fn archive_gap_age_is_scoped_to_database_archive_and_generation() {
        let start = std::time::Instant::now();
        let generation = gap_generation("generation-a");
        let mut tracker = ArchiveGapTracker::default();
        for (database, archive, elapsed) in [
            ("database-a", "archive-a", 0),
            ("database-b", "archive-a", 600),
            ("database-a", "archive-b", 1200),
        ] {
            let _ = tracker.observe(
                gap_mailbox(database, archive),
                Some(&generation),
                Some(3),
                false,
                start + std::time::Duration::from_secs(elapsed),
            );
        }
        for (database, archive, age) in [
            ("database-a", "archive-a", 1800),
            ("database-b", "archive-a", 1200),
            ("database-a", "archive-b", 600),
        ] {
            assert_eq!(
                tracker.observe(
                    gap_mailbox(database, archive),
                    Some(&generation),
                    Some(3),
                    false,
                    start + ARCHIVE_GAP_CRITICAL_AGE,
                ),
                Some(std::time::Duration::from_secs(age)),
            );
        }
        assert_eq!(
            tracker.observe(
                gap_mailbox("database-a", "archive-a"),
                Some(&gap_generation("generation-b")),
                Some(3),
                false,
                start + ARCHIVE_GAP_CRITICAL_AGE,
            ),
            Some(std::time::Duration::ZERO),
        );
        assert_eq!(
            tracker.observe(
                gap_mailbox("database-a", "archive-a"),
                None,
                Some(3),
                false,
                start + ARCHIVE_GAP_CRITICAL_AGE,
            ),
            None,
        );
        assert_eq!(
            tracker.observe(
                gap_mailbox("database-b", "archive-a"),
                Some(&generation),
                Some(3),
                false,
                start + ARCHIVE_GAP_CRITICAL_AGE,
            ),
            Some(std::time::Duration::from_mins(20)),
        );
    }

    #[test]
    fn archive_gap_age_forgets_pending_unavailable_and_invalid_observations() {
        let start = std::time::Instant::now();
        let generation = gap_generation("generation-a");
        let blank = gap_generation(" \t");
        let oversized = gap_generation(&"x".repeat(MAX_ARCHIVE_GAP_GENERATION_BYTES + 1));
        for (identity, gap, pending) in [
            (Some(&generation), Some(3), true),
            (None, Some(3), false),
            (Some(&generation), None, false),
            (Some(&blank), Some(3), false),
            (Some(&oversized), Some(3), false),
        ] {
            let mut tracker = ArchiveGapTracker::default();
            let _ = tracker.observe(
                gap_mailbox("database", "archive"),
                Some(&generation),
                Some(3),
                false,
                start,
            );
            assert_eq!(
                tracker.observe(
                    gap_mailbox("database", "archive"),
                    identity,
                    gap,
                    pending,
                    start + ARCHIVE_GAP_CRITICAL_AGE,
                ),
                None,
            );
            assert!(tracker.observations.is_empty());
            assert_eq!(
                tracker.observe(
                    gap_mailbox("database", "archive"),
                    Some(&generation),
                    Some(3),
                    false,
                    start + ARCHIVE_GAP_CRITICAL_AGE,
                ),
                Some(std::time::Duration::ZERO),
            );
        }
    }

    #[test]
    fn archive_gap_tracking_is_bounded_and_retains_recent_observations() {
        let start = std::time::Instant::now();
        let generation = gap_generation("generation-a");
        let mut tracker = ArchiveGapTracker::default();
        for index in 0..MAX_ARCHIVE_GAP_OBSERVATIONS {
            let _ = tracker.observe(
                gap_mailbox(&format!("database-{index}"), "archive"),
                Some(&generation),
                Some(3),
                false,
                start,
            );
        }
        let _ = tracker.observe(
            gap_mailbox("database-0", "archive"),
            Some(&generation),
            Some(3),
            false,
            start + std::time::Duration::from_secs(1),
        );
        let _ = tracker.observe(
            gap_mailbox("database-extra", "archive"),
            Some(&generation),
            Some(3),
            false,
            start + std::time::Duration::from_secs(2),
        );
        assert_eq!(tracker.observations.len(), MAX_ARCHIVE_GAP_OBSERVATIONS);
        assert_eq!(
            tracker.observe(
                gap_mailbox("database-1", "archive"),
                Some(&generation),
                Some(3),
                false,
                start + ARCHIVE_GAP_CRITICAL_AGE,
            ),
            Some(std::time::Duration::ZERO),
            "eviction must forget an age instead of manufacturing persistence",
        );
        assert_eq!(
            tracker.observe(
                gap_mailbox("database-0", "archive"),
                Some(&generation),
                Some(3),
                false,
                start + ARCHIVE_GAP_CRITICAL_AGE,
            ),
            Some(ARCHIVE_GAP_CRITICAL_AGE),
        );
        assert_eq!(tracker.observations.len(), MAX_ARCHIVE_GAP_OBSERVATIONS);
    }

    #[test]
    fn archive_gap_age_forgets_out_of_order_observation() {
        let start = std::time::Instant::now();
        let generation = gap_generation("generation-a");
        let mut tracker = ArchiveGapTracker::default();
        let _ = tracker.observe(
            gap_mailbox("database", "archive"),
            Some(&generation),
            Some(3),
            false,
            start + ARCHIVE_GAP_CRITICAL_AGE,
        );
        assert_eq!(
            tracker.observe(
                gap_mailbox("database", "archive"),
                Some(&generation),
                Some(3),
                false,
                start,
            ),
            None,
        );
        assert!(tracker.observations.is_empty());
        assert_eq!(
            tracker.observe(
                gap_mailbox("database", "archive"),
                Some(&generation),
                Some(3),
                false,
                start + ARCHIVE_GAP_CRITICAL_AGE + std::time::Duration::from_secs(1),
            ),
            Some(std::time::Duration::ZERO),
        );
    }

    #[cfg(unix)]
    #[test]
    fn archive_gap_age_restarts_when_restored_inode_keeps_generation_token() {
        let start = std::time::Instant::now();
        let generation = gap_generation("preserved-generation");
        let mut tracker = ArchiveGapTracker::default();
        let _ = tracker.observe(
            gap_mailbox("database", "archive"),
            Some(&generation),
            Some(3),
            false,
            start,
        );
        let restored = ArchiveGapGeneration {
            inode: 2,
            ..generation
        };
        assert_eq!(
            tracker.observe(
                gap_mailbox("database", "archive"),
                Some(&restored),
                Some(3),
                false,
                start + ARCHIVE_GAP_CRITICAL_AGE,
            ),
            Some(std::time::Duration::ZERO),
        );
    }

    #[test]
    fn idle_archive_gap_health_escalates_at_the_exact_persistence_boundary() {
        let config = Config::default();
        for (age, readiness, color) in [
            (None, "warn", "yellow"),
            (Some(std::time::Duration::ZERO), "warn", "yellow"),
            (
                ARCHIVE_GAP_CRITICAL_AGE.checked_sub(std::time::Duration::from_millis(1)),
                "warn",
                "yellow",
            ),
            (Some(ARCHIVE_GAP_CRITICAL_AGE), "fail", "red"),
            (
                Some(ARCHIVE_GAP_CRITICAL_AGE + std::time::Duration::from_millis(1)),
                "fail",
                "red",
            ),
        ] {
            let mut observation = semantic("ok", "sqlite is ahead of the archive by 2 message(s)");
            observation.archive_message_gap = Some(2);
            let mut verdicts = compute_health_verdicts(
                &config,
                true,
                &observation,
                &healthy_integrity_metrics(),
                None,
                false,
            );
            apply_idle_archive_gap_health(&mut observation, &mut verdicts, false, age);
            assert_eq!(observation.status, readiness);
            assert_eq!(verdicts.semantic_readiness.status, color);
            assert_eq!(verdicts.archive_db_parity.status, color);
            assert!(verdicts.archive_db_parity.critical);
            assert_eq!(verdicts.db_health.status, "green");
            assert_eq!(verdicts.write_health.status, "green");
            assert_eq!(verdicts.rollup_level(), verdicts.archive_db_parity.level());
            if age.is_none() {
                assert!(observation.detail.contains("age is unavailable"));
            } else if color == "red" {
                assert!(observation.detail.contains("30-minute bound"));
            }
        }
    }

    #[test]
    fn idle_archive_gap_health_ignores_active_converged_and_skipped_inventory() {
        let config = Config::default();
        for (gap, pending) in [(Some(2), true), (Some(0), false), (None, false)] {
            let mut observation = semantic("ok", "inventory observation");
            observation.archive_message_gap = gap;
            let mut verdicts = compute_health_verdicts(
                &config,
                true,
                &observation,
                &healthy_integrity_metrics(),
                None,
                pending,
            );
            apply_idle_archive_gap_health(
                &mut observation,
                &mut verdicts,
                pending,
                Some(ARCHIVE_GAP_CRITICAL_AGE),
            );
            assert_eq!(observation.status, "ok");
            assert_eq!(observation.detail, "inventory observation");
            assert_eq!(verdicts.semantic_readiness.status, "green");
            assert_eq!(verdicts.archive_db_parity.status, "green");
        }
    }

    #[test]
    fn idle_archive_gap_health_preserves_existing_failures() {
        let config = Config::default();
        for age in [None, Some(ARCHIVE_GAP_CRITICAL_AGE)] {
            let mut observation = semantic(
                "fail",
                "sqlite schema missing required health_check tables: messages",
            );
            observation.archive_message_gap = Some(2);
            let prior_detail = observation.detail.clone();
            let mut verdicts = compute_health_verdicts(
                &config,
                true,
                &observation,
                &healthy_integrity_metrics(),
                None,
                false,
            );
            apply_idle_archive_gap_health(&mut observation, &mut verdicts, false, age);
            assert_eq!(observation.status, "fail");
            assert_eq!(observation.detail, prior_detail);
            assert_eq!(verdicts.semantic_readiness.status, "red");
            assert_eq!(verdicts.semantic_readiness.detail, prior_detail);
            assert_eq!(verdicts.db_health.status, "green");
            assert_eq!(verdicts.write_health.status, "red");
        }

        let mut observation = semantic("ok", "sqlite is ahead of the archive by 2 message(s)");
        observation.archive_message_gap = Some(2);
        let mut verdicts = compute_health_verdicts(
            &config,
            true,
            &observation,
            &healthy_integrity_metrics(),
            Some("no completed op for 900000 ms"),
            false,
        );
        apply_idle_archive_gap_health(&mut observation, &mut verdicts, false, None);
        assert_eq!(verdicts.archive_db_parity.status, "red");
        assert_eq!(verdicts.semantic_readiness.status, "red");
        assert_eq!(observation.status, "fail");
        assert!(observation.detail.contains("drain stalled"));
        assert_eq!(verdicts.db_health.status, "green");
        assert_eq!(verdicts.write_health.status, "green");
    }

    #[test]
    fn semantic_archive_gap_wire_format_preserves_skipped_and_legacy_responses() {
        let legacy = json!({"status": "ok", "detail": "parity skipped"});
        let mut response: SemanticReadinessResponse =
            serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(response.archive_message_gap, None);
        assert_eq!(serde_json::to_value(&response).unwrap(), legacy);

        response.archive_message_gap = Some(0);
        assert_eq!(
            serde_json::to_value(&response).unwrap()["archive_message_gap"],
            0
        );
        response.archive_message_gap = Some(2);
        let encoded = serde_json::to_value(&response).unwrap();
        assert_eq!(encoded["archive_message_gap"], 2);
        let decoded: SemanticReadinessResponse = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.archive_message_gap, Some(2));
    }

    #[test]
    fn idle_archive_gap_is_critical_yellow_until_inventory_converges() {
        let config = Config::default();
        let mut observation = semantic("ok", "sqlite is ahead of the archive by 2 message(s)");
        observation.archive_message_gap = Some(2);
        let verdicts = compute_health_verdicts(
            &config,
            true,
            &observation,
            &healthy_integrity_metrics(),
            None,
            false,
        );
        assert_eq!(verdicts.archive_db_parity.status, "yellow");
        assert!(verdicts.archive_db_parity.critical);
        assert!(
            verdicts
                .archive_db_parity
                .detail
                .contains("no pending archive writes")
        );
        assert!(
            verdicts
                .archive_db_parity
                .detail
                .contains("convergence is unverified")
        );
        assert_eq!(verdicts.db_health.status, "green");
        assert_eq!(verdicts.write_health.status, "green");
        assert_eq!(
            verdicts.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Yellow
        );
        assert!(
            verdicts
                .failing_names()
                .iter()
                .any(|name| name == "archive_db_parity")
        );

        observation.archive_message_gap = Some(0);
        observation.detail = "Archive and sqlite inventory are aligned".into();
        let converged = compute_health_verdicts(
            &config,
            true,
            &observation,
            &healthy_integrity_metrics(),
            None,
            false,
        );
        assert_eq!(converged.archive_db_parity.status, "green");
        assert_eq!(
            converged.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Green
        );
    }

    #[test]
    fn pending_archive_work_includes_dequeued_and_coalescing_writes() {
        use mcp_agent_mail_storage::ArchiveLagSnapshot;
        for lag in [
            ArchiveLagSnapshot {
                backlog_depth: 1,
                ..Default::default()
            },
            ArchiveLagSnapshot {
                coalescer_pending: 1,
                ..Default::default()
            },
            ArchiveLagSnapshot {
                wbq_depth: 1,
                ..Default::default()
            },
            ArchiveLagSnapshot {
                wbq_inflight_oldest_age_us: 1,
                ..Default::default()
            },
            ArchiveLagSnapshot {
                wbq_inflight_execution_us: 1,
                ..Default::default()
            },
            ArchiveLagSnapshot {
                oldest_unmaterialized_us: 1,
                ..Default::default()
            },
        ] {
            assert!(
                archive_writes_pending(&lag),
                "live archive work must tolerate the inventory gap"
            );
        }
        assert!(!archive_writes_pending(&ArchiveLagSnapshot::default()));
        assert!(
            !archive_writes_pending(&ArchiveLagSnapshot {
                enqueued_total: 10,
                drained_total: 8,
                dropped_total: 2,
                ..Default::default()
            }),
            "historical failures cannot excuse an idle archive gap indefinitely"
        );
    }

    #[test]
    fn green_archive_parity_discloses_inventory_not_bare_aligned() {
        // bead hfdt-p311n: a green archive_db_parity verdict must never hide
        // visibly unequal archive/db counts behind a bare "aligned" claim. The
        // old code returned Green + "git archive and sqlite index are aligned"
        // regardless of the drift the semantic detail already reported.
        let config = Config::from_env();
        let drift_detail = "archive projects=13, agents=332, messages=1496, \
             db projects=13, agents=338, messages=1498";
        let mut observation = semantic("ok", drift_detail);
        observation.archive_message_gap = Some(2);
        let verdicts = compute_health_verdicts(
            &config,
            true,
            &observation,
            &healthy_integrity_metrics(),
            None,
            true,
        );
        assert_eq!(verdicts.archive_db_parity.status, "green");
        assert!(
            verdicts.archive_db_parity.detail.contains("agents=338")
                && verdicts.archive_db_parity.detail.contains("messages=1498"),
            "a green parity verdict must disclose the actual db/archive counts, \
             not claim bare alignment: {}",
            verdicts.archive_db_parity.detail
        );
        assert_ne!(
            verdicts.archive_db_parity.detail, "git archive and sqlite index are aligned",
            "must not assert bare alignment over visibly unequal counts"
        );
    }

    #[test]
    fn unavailable_archive_sample_is_unknown_and_preserves_known_stalls() {
        let mut lag = mcp_agent_mail_storage::ArchiveLagSnapshot::default();
        let complete = ArchiveLagHealthResponse::from_sample(&lag, None, 1_000_000, 30_000_000);
        assert_eq!(complete.backlog_depth, Some(0));
        assert_eq!(complete.oldest_unmaterialized_ms, Some(0));
        assert!(!complete.warning);

        let lock = "commit_coalescer.progress";
        let unknown =
            ArchiveLagHealthResponse::from_sample(&lag, Some(lock), 1_000_000, 30_000_000);
        let value = serde_json::to_value(unknown).unwrap();
        assert_eq!(value["unavailable_lock"], lock);
        assert_eq!(value["warning"], true);
        for field in [
            "backlog_depth",
            "backlog_oldest_age_ms",
            "coalescer_oldest_age_ms",
            "coalescer_since_progress_ms",
            "oldest_unmaterialized_ms",
        ] {
            assert!(
                value[field].is_null(),
                "missing {field} must not become zero"
            );
        }

        let mut verdicts = compute_health_verdicts(
            &Config::from_env(),
            true,
            &semantic("ok", "archive and sqlite aligned"),
            &healthy_integrity_metrics(),
            None,
            true,
        );
        assert_eq!(verdicts.archive_db_parity.status, "green");
        apply_archive_sample_unavailable(&mut verdicts, lock, None);
        assert_eq!(verdicts.archive_db_parity.status, "yellow");
        assert!(verdicts.archive_db_parity.detail.contains(lock));
        apply_archive_sample_unavailable(&mut verdicts, lock, Some(std::time::Duration::ZERO));
        assert_eq!(verdicts.archive_db_parity.status, "yellow");

        lag.wbq_inflight_execution_us = 31_000_000;
        lag.oldest_unmaterialized_us = 31_000_000;
        let unknown =
            ArchiveLagHealthResponse::from_sample(&lag, Some(lock), 1_000_000, 30_000_000);
        assert!(unknown.drain_stalled);
        assert_eq!(unknown.wbq_inflight_execution_ms, 31_000);
        assert_eq!(unknown.oldest_unmaterialized_ms, None);
        let stall = archive_drain_stall_detail(&lag, 30_000_000).unwrap();
        let mut stalled = compute_health_verdicts(
            &Config::from_env(),
            true,
            &semantic("ok", "archive is behind sqlite"),
            &healthy_integrity_metrics(),
            Some(&stall),
            true,
        );
        apply_archive_sample_unavailable(&mut stalled, lock, None);
        assert_eq!(stalled.archive_db_parity.status, "red");
        assert!(stalled.archive_db_parity.detail.contains("drain stalled"));
        assert!(stalled.archive_db_parity.detail.contains(lock));
    }

    #[test]
    fn stalled_archive_drain_makes_parity_red_and_critical() {
        // br-kp1in.23: 2026-09-23 instance A held 3,453 queued archive writes
        // with zero drain progress while every critical verdict stayed green.
        let config = Config::from_env();
        let drift_detail = "sqlite is ahead of the archive by 3235 message(s)";
        let mut observation = semantic("ok", drift_detail);
        observation.archive_message_gap = Some(3235);
        let stalled = compute_health_verdicts(
            &config,
            true,
            &observation,
            &healthy_integrity_metrics(),
            Some("wbq depth 3453, no completed op for 900000 ms"),
            true,
        );
        assert_eq!(stalled.archive_db_parity.status, "red");
        assert!(stalled.archive_db_parity.critical);
        assert!(
            stalled.archive_db_parity.detail.contains("drain stalled")
                && stalled.archive_db_parity.detail.contains("wbq depth 3453")
                && stalled.archive_db_parity.detail.contains(drift_detail),
            "the stall verdict must name the stall and keep the inventory: {}",
            stalled.archive_db_parity.detail
        );
        assert_eq!(
            stalled.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Red
        );
        assert!(
            stalled
                .failing_names()
                .contains(&"archive_db_parity".to_string())
        );

        // The same inventory with a draining queue is tolerated write-behind lag.
        let draining = compute_health_verdicts(
            &config,
            true,
            &observation,
            &healthy_integrity_metrics(),
            None,
            true,
        );
        assert_eq!(draining.archive_db_parity.status, "green");
        assert_eq!(
            draining.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Green
        );
    }

    #[test]
    fn stalled_coalescer_with_empty_wbq_makes_parity_red_and_critical() {
        let lag = mcp_agent_mail_storage::ArchiveLagSnapshot {
            coalescer_pending: 1,
            coalescer_oldest_age_us: 900_000_000,
            coalescer_since_progress_us: 900_000_000,
            ..Default::default()
        };
        let detail = archive_drain_stall_detail(&lag, 30_000_000)
            .expect("a stuck Git commit is a stalled archive drain even with an empty WBQ");
        let verdicts = compute_health_verdicts(
            &Config::from_env(),
            true,
            &semantic("ok", "archive files and sqlite messages are aligned"),
            &healthy_integrity_metrics(),
            Some(&detail),
            archive_writes_pending(&lag),
        );
        assert_eq!(verdicts.archive_db_parity.status, "red");
        assert!(verdicts.archive_db_parity.critical);
        assert!(
            verdicts
                .archive_db_parity
                .detail
                .contains("coalescer pending 1")
        );
        assert_eq!(
            verdicts.rollup_level(),
            mcp_agent_mail_core::HealthLevel::Red
        );

        let progressing = mcp_agent_mail_storage::ArchiveLagSnapshot {
            coalescer_since_progress_us: 1_000,
            ..lag
        };
        assert!(
            archive_drain_stall_detail(&progressing, 30_000_000).is_none(),
            "old requests with recent commit progress remain ordinary catch-up lag"
        );
    }

    #[test]
    fn transport_decode_probe_round_trips() {
        assert!(probe_transport_decode().is_ok());
    }
    use std::sync::{Mutex, OnceLock};

    static HEALTH_CHECK_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    #[test]
    fn retention_inventory_failure_is_yellow_and_not_database_corruption() {
        use mcp_agent_mail_core::HealthLevel;
        let verdict = retention_health_verdict(&Err("injected inventory failure".to_string()));
        assert_eq!(verdict.level(), HealthLevel::Yellow);
        assert!(!verdict.critical);
        assert!(verdict.detail.contains("injected inventory failure"));
        assert_eq!(HealthLevel::Red.max(verdict.level()), HealthLevel::Red);
    }

    #[test]
    fn memory_retention_is_inapplicable_without_inspecting_storage() {
        let config = Config {
            database_url: "sqlite:///:memory:".to_string(),
            storage_root: PathBuf::from("/not-inspected-by-retention"),
            ..Config::default()
        };
        let result = health_check_retention_block(&config);
        assert!(matches!(&result, Ok(None)));
        assert_eq!(
            retention_health_verdict(&result).level(),
            mcp_agent_mail_core::HealthLevel::Green
        );
    }

    #[test]
    fn retention_probe_reports_resident_debt_from_actual_staging_files() {
        use mcp_agent_mail_core::HealthLevel;
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("retention.db");
        std::fs::write(&primary, [0_u8; 128]).unwrap();
        let stage = root.join(".mcp-agent-mail-proactive-backup-health-probe");
        std::fs::create_dir(&stage).unwrap();
        std::fs::File::create(stage.join("snapshot.sqlite3"))
            .unwrap()
            .set_len(4_096)
            .unwrap();
        let mut config = Config {
            database_url: format!("sqlite:///{}", primary.display()),
            storage_root: root,
            doctor_retention_alert_bytes: 512,
            ..Config::default()
        };
        let result = health_check_retention_block(&config);
        let response = result.as_ref().unwrap().as_ref().unwrap();
        assert!(response.resident_attention);
        assert!(!response.reclaimable_attention);
        assert_eq!(response.resident_bytes, 4_096);
        assert_eq!(
            retention_health_verdict(&result).level(),
            HealthLevel::Yellow
        );
        let json = serde_json::to_value(response).unwrap();
        assert_eq!(json["resident_attention"], true);

        config.doctor_retention_alert_bytes = 0;
        let disabled = health_check_retention_block(&config);
        assert_eq!(
            retention_health_verdict(&disabled).level(),
            HealthLevel::Green
        );
        let disabled = disabled.unwrap().unwrap();
        assert_eq!(disabled.resident_bytes, 4_096);
        assert!(!disabled.resident_attention);
        assert!(!disabled.reclaimable_attention);
        assert_eq!(std::fs::read(&primary).unwrap(), [0_u8; 128]);
    }

    #[test]
    fn retained_stage_count_degrades_health_even_with_byte_alerts_disabled() {
        use mcp_agent_mail_core::HealthLevel;
        for legacy in [false, true] {
            let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
            let primary = root.join("retention.db");
            std::fs::write(&primary, [0_u8; 128]).unwrap();
            let config = Config {
                database_url: format!("sqlite:///{}", primary.display()),
                storage_root: root.clone(),
                doctor_retention_alert_bytes: 0,
                ..Config::default()
            };
            for ordinal in 0..3 {
                if legacy {
                    std::fs::write(
                        root.join(format!(".snapshot-inspect-{ordinal}.sqlite3")),
                        b"evidence",
                    )
                    .unwrap();
                } else {
                    let stage = root.join(format!(".mcp-agent-mail-proactive-backup-{ordinal}"));
                    std::fs::create_dir(&stage).unwrap();
                    std::fs::write(stage.join("snapshot.sqlite3"), b"evidence").unwrap();
                }
                let result = health_check_retention_block(&config);
                let response = result.as_ref().unwrap().as_ref().unwrap();
                let staging = response.automatic_backup_staging.as_ref().unwrap();
                assert_eq!(staging.retained_artifacts, ordinal + 1);
                assert_eq!(
                    staging.retained_bytes,
                    8 * u64::try_from(ordinal + 1).unwrap()
                );
                assert!(!response.resident_attention);
                assert!(!response.reclaimable_attention);
                let verdict = retention_health_verdict(&result);
                if ordinal < 2 {
                    assert_eq!(verdict.level(), HealthLevel::Green, "{}", verdict.detail);
                    assert!(staging.refusal.is_none());
                } else {
                    assert_eq!(verdict.level(), HealthLevel::Yellow, "{}", verdict.detail);
                    assert!(!verdict.critical);
                    assert!(
                        verdict
                            .detail
                            .contains("automatic backups refused: 3 retained staging artifacts")
                    );
                    assert!(
                        verdict
                            .detail
                            .contains("am doctor reclaim does not move these stages")
                    );
                    let value = serde_json::to_value(response).unwrap();
                    assert_eq!(value["automatic_backup_staging"]["retained_artifacts"], 3);
                    assert!(value["automatic_backup_staging"]["refusal"].is_string());
                }
            }
            assert_eq!(std::fs::read(&primary).unwrap(), [0_u8; 128]);
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 4);
        }
    }

    #[test]
    fn retained_legacy_bytes_refuse_health_before_the_count_limit() {
        use mcp_agent_mail_core::HealthLevel;
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("retention.db");
        std::fs::write(&primary, [0_u8; 128]).unwrap();
        let legacy = root.join(".snapshot-inspect-large.sqlite3");
        let limit = mcp_agent_mail_db::recovery_retention::staging::STAGING_BYTES_FLOOR;
        std::fs::File::create(&legacy)
            .unwrap()
            .set_len(limit)
            .unwrap();
        let config = Config {
            database_url: format!("sqlite:///{}", primary.display()),
            storage_root: root,
            doctor_retention_alert_bytes: 0,
            ..Config::default()
        };
        let result = health_check_retention_block(&config);
        let response = result.as_ref().unwrap().as_ref().unwrap();
        let staging = response.automatic_backup_staging.as_ref().unwrap();
        assert_eq!(staging.retained_artifacts, 1);
        assert_eq!(staging.projected_bytes, 256);
        assert!(staging.refusal.as_ref().unwrap().contains("exceed"));
        assert_eq!(
            response.resident_bytes_by_category["proactive_backup_staging"],
            limit
        );
        assert_eq!(
            retention_health_verdict(&result).level(),
            HealthLevel::Yellow
        );
        assert_eq!(std::fs::metadata(&legacy).unwrap().len(), limit);
        assert_eq!(std::fs::read(&primary).unwrap(), [0_u8; 128]);
    }

    #[test]
    fn unknown_wal_size_is_unavailable_backup_evidence_not_an_empty_generation() {
        use mcp_agent_mail_core::HealthLevel;
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("retention.db");
        std::fs::write(&primary, [0_u8; 128]).unwrap();
        std::fs::create_dir(root.join("retention.db-wal")).unwrap();
        let config = Config {
            database_url: format!("sqlite:///{}", primary.display()),
            storage_root: root,
            doctor_retention_alert_bytes: 0,
            ..Config::default()
        };
        let result = health_check_retention_block(&config);
        assert!(
            result
                .as_ref()
                .unwrap_err()
                .contains("assessment unavailable")
        );
        let verdict = retention_health_verdict(&result);
        assert_eq!(verdict.level(), HealthLevel::Yellow);
        assert!(!verdict.critical);
        assert!(!verdict.detail.contains("automatic backups refused"));
        assert_eq!(std::fs::read(&primary).unwrap(), [0_u8; 128]);
    }

    #[cfg(unix)]
    #[test]
    fn retention_probe_does_not_hide_a_staging_symlink_as_an_absent_block() {
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("retention.db");
        std::fs::write(&primary, [0_u8; 128]).unwrap();
        let linked = root.join(".mcp-agent-mail-proactive-backup-linked");
        std::os::unix::fs::symlink(&root, &linked).unwrap();
        let config = Config {
            database_url: format!("sqlite:///{}", primary.display()),
            storage_root: root.clone(),
            // Disabling byte alarms must not turn an inventory error green.
            doctor_retention_alert_bytes: 0,
            ..Config::default()
        };
        let result = health_check_retention_block(&config);
        assert!(
            result.is_err(),
            "unavailable inventory must not become Ok(None)"
        );
        let verdict = retention_health_verdict(&result);
        assert_eq!(verdict.level(), mcp_agent_mail_core::HealthLevel::Yellow);
        assert!(!verdict.critical);
        assert_eq!(std::fs::read_link(&linked).unwrap(), root);
        assert_eq!(std::fs::read(&primary).unwrap(), [0_u8; 128]);
    }

    #[test]
    fn retention_probe_keeps_resident_attention_after_move_only_consolidation() {
        use mcp_agent_mail_core::HealthLevel;
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("retention.db");
        std::fs::write(&primary, [0_u8; 128]).unwrap();
        let stage = root.join(".mcp-agent-mail-proactive-backup-health-move");
        std::fs::create_dir(&stage).unwrap();
        let evidence = [7_u8; 4_096];
        std::fs::write(stage.join("snapshot.sqlite3"), evidence).unwrap();
        let config = Config {
            database_url: format!("sqlite:///{}", primary.display()),
            storage_root: root.clone(),
            doctor_retention_alert_bytes: 512,
            ..Config::default()
        };
        let before = health_check_retention_block(&config).unwrap().unwrap();
        assert!(before.resident_attention);
        assert!(!before.reclaimable_attention);
        assert_eq!(before.resident_bytes, 4_096);
        assert_eq!(
            before.resident_bytes_by_category["proactive_backup_staging"],
            4_096
        );

        // An operator's explicit move changes the category, not the disk debt.
        // No health code is authorized to perform this move itself.
        let destination = root.join("doctor/reclaimable/health-move");
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::rename(&stage, &destination).unwrap();
        let result = health_check_retention_block(&config);
        let after = result.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(after.resident_bytes, before.resident_bytes);
        assert_eq!(after.reclaimable_staging_bytes, 4_096);
        assert_eq!(
            after.resident_bytes_by_category["reclaimable_staging"],
            4_096
        );
        assert!(after.resident_attention);
        assert!(!after.reclaimable_attention);
        assert_eq!(
            retention_health_verdict(&result).level(),
            HealthLevel::Yellow
        );
        assert_eq!(
            std::fs::read(destination.join("snapshot.sqlite3")).unwrap(),
            evidence
        );
        assert_eq!(std::fs::read(&primary).unwrap(), [0_u8; 128]);
    }

    #[test]
    fn retention_probe_preserves_the_independent_reclaimable_alarm() {
        use mcp_agent_mail_core::HealthLevel;
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("retention.db");
        std::fs::write(&primary, [0_u8; 128]).unwrap();
        let debris = root.join("retention.db.corrupt7");
        std::fs::write(&debris, [7_u8; 1_024]).unwrap();
        let config = Config {
            database_url: format!("sqlite:///{}", primary.display()),
            storage_root: root,
            doctor_retention_alert_bytes: 512,
            // The effective category budget is 5 * 128 = 640 bytes, so
            // this quarantine is selected even though resident < 20 * 128.
            doctor_retention_max_bytes_per_category: 1,
            ..Config::default()
        };
        let result = health_check_retention_block(&config);
        let response = result.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(response.resident_bytes, 1_024);
        assert_eq!(response.reclaimable_bytes, 1_024);
        assert!(!response.resident_attention);
        assert!(response.reclaimable_attention);
        assert_eq!(
            retention_health_verdict(&result).level(),
            HealthLevel::Yellow
        );
        assert_eq!(std::fs::read(&debris).unwrap(), [7_u8; 1_024]);
        assert_eq!(std::fs::read(&primary).unwrap(), [0_u8; 128]);
    }

    #[test]
    fn retention_probe_keeps_large_mailbox_backups_below_the_ratio_green() {
        use mcp_agent_mail_core::HealthLevel;
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("retention.db");
        std::fs::write(&primary, [0_u8; 1_024]).unwrap();
        let stage = root.join(".mcp-agent-mail-proactive-backup-health-ratio");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("snapshot.sqlite3"), [7_u8; 4_096]).unwrap();
        let config = Config {
            database_url: format!("sqlite:///{}", primary.display()),
            storage_root: root,
            doctor_retention_alert_bytes: 512,
            ..Config::default()
        };
        let result = health_check_retention_block(&config);
        let response = result.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(response.resident_bytes, 4_096);
        assert!(!response.resident_attention);
        assert!(!response.reclaimable_attention);
        assert_eq!(
            retention_health_verdict(&result).level(),
            HealthLevel::Green
        );
        assert_eq!(
            std::fs::read(stage.join("snapshot.sqlite3")).unwrap(),
            [7_u8; 4_096]
        );
    }

    #[test]
    fn retention_response_accepts_legacy_payloads_without_the_resident_flag() {
        let legacy = json!({
            "resident_bytes": 1_024,
            "resident_bytes_by_category": {"direct_backup": 1_024},
            "reclaimable_staging_bytes": 0,
            "reclaimable_bytes": 0,
            "live_database_bytes": 128,
            "reclaimable_attention": false,
        });
        let response: RetentionHealthResponse = serde_json::from_value(legacy).unwrap();
        assert!(!response.resident_attention);
        assert_eq!(response.resident_bytes, 1_024);
        assert!(response.automatic_backup_staging.is_none());
        assert_eq!(
            retention_health_verdict(&Ok(Some(response))).level(),
            mcp_agent_mail_core::HealthLevel::Yellow,
            "an older payload without staging evidence cannot prove admission"
        );
    }

    #[test]
    fn health_check_retention_contributor_reports_the_live_inventory() {
        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let primary = root.join("storage.sqlite3");
        let conn = DbConn::open_file(primary.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .unwrap();
        drop(conn);
        let bytes = std::fs::metadata(&primary)
            .unwrap()
            .len()
            .checked_mul(21)
            .unwrap()
            .max(1_024);
        let stage = root.join(".mcp-agent-mail-proactive-backup-health-response");
        std::fs::create_dir(&stage).unwrap();
        std::fs::File::create(stage.join("snapshot.sqlite3"))
            .unwrap()
            .set_len(bytes)
            .unwrap();
        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", primary.display())),
                ("STORAGE_ROOT", &root.display().to_string()),
                ("DOCTOR_RETENTION_ALERT_BYTES", "512"),
            ],
            || {
                Config::reset_cached();
                assert_eq!(Config::get().doctor_retention_alert_bytes, 512);
                let ctx = McpContext::new(Cx::for_testing(), 1);
                let response = health_check(&ctx).expect("health response");
                let value: serde_json::Value = serde_json::from_str(&response).unwrap();
                assert_eq!(value["retention"]["resident_attention"], true, "{value}");
                assert_eq!(
                    value["retention"]["reclaimable_attention"], false,
                    "{value}"
                );
                assert_eq!(
                    value["retention"]["resident_bytes_by_category"]["proactive_backup_staging"],
                    bytes,
                    "{value}"
                );
                let contributor = value["health_level_contributors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry["name"] == "retention")
                    .unwrap_or_else(|| panic!("retention contributor missing: {value}"));
                assert_eq!(contributor["level"], "yellow", "{value}");
                assert!(
                    contributor["detail"]
                        .as_str()
                        .unwrap()
                        .contains("this is not database corruption"),
                    "{value}"
                );
                // Independent live signals may be red. Retention must never
                // erase them, and a retention alarm must never leave green.
                assert!(
                    matches!(value["health_level"].as_str(), Some("yellow" | "red")),
                    "{value}"
                );
            },
        );
        assert_eq!(
            std::fs::metadata(stage.join("snapshot.sqlite3"))
                .unwrap()
                .len(),
            bytes
        );
    }

    #[test]
    fn health_check_names_a_damaged_message_file_until_it_is_put_back() {
        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let primary = root.join("storage.sqlite3");
        let conn = DbConn::open_file(primary.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .unwrap();
        drop(conn);
        let month = root.join("projects/demo/messages/2026/12");
        std::fs::create_dir_all(&month).unwrap();
        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", primary.display())),
                ("STORAGE_ROOT", &root.display().to_string()),
            ],
            || {
                Config::reset_cached();
                let report = || {
                    let ctx = McpContext::new(Cx::for_testing(), 1);
                    let response = health_check(&ctx).expect("health response");
                    let value: serde_json::Value = serde_json::from_str(&response).unwrap();
                    let entry = value["health_level_contributors"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|entry| entry["name"] == "message_files")
                        .cloned();
                    (value["health_level"].clone(), entry)
                };
                let scan = || mcp_agent_mail_db::id_floor::max_message_id_in_archive(&root);
                assert_eq!(report().1, None);

                for (name, level) in [
                    ("2026-12-01T10-00-00Z__hello__7.md", "yellow"),
                    ("stray.md", "red"),
                ] {
                    let file = month.join(name);
                    std::fs::write(&file, "---json\n{\"id\": 7").unwrap();
                    assert_eq!(scan().is_err(), level == "red", "{name}");
                    let (overall, entry) = report();
                    let entry = entry.unwrap_or_else(|| panic!("{name} is not reported"));
                    assert_eq!(entry["level"], level, "{entry}");
                    assert!(
                        entry["detail"]
                            .as_str()
                            .unwrap()
                            .contains(&file.display().to_string()),
                        "{entry}"
                    );
                    assert_ne!(overall, "green", "{name}");

                    std::fs::write(&file, "---json\n{\"id\": 7}\n---\n").unwrap();
                    assert_eq!(scan().unwrap(), Some(7), "{name}");
                    assert_eq!(report().1, None, "{name}");
                }
            },
        );
    }

    // ── redact_database_url ──

    #[test]
    fn redact_hides_password_in_postgres_url() {
        assert_eq!(
            redact_database_url("postgres://user:secret@localhost/db"),
            "postgres://****@localhost/db"
        );
    }

    #[test]
    fn redact_hides_password_in_sqlite_userinfo() {
        assert_eq!(
            redact_database_url("sqlite://admin:pass123@/data/test.db"),
            "sqlite://****@/data/test.db"
        );
    }

    #[test]
    fn redact_preserves_url_without_credentials() {
        assert_eq!(
            redact_database_url("sqlite:///data/agent_mail.db"),
            "sqlite:///data/agent_mail.db"
        );
        assert_eq!(
            redact_database_url("sqlite:///data/agent@mail.db"),
            "sqlite:///data/agent@mail.db"
        );
    }

    #[test]
    fn redact_preserves_plain_path() {
        assert_eq!(
            redact_database_url("/data/agent_mail.db"),
            "/data/agent_mail.db"
        );
    }

    #[test]
    fn redact_handles_empty_string() {
        assert_eq!(redact_database_url(""), "");
    }

    #[test]
    fn redact_handles_no_at_sign() {
        assert_eq!(
            redact_database_url("postgres://localhost/db"),
            "postgres://localhost/db"
        );
    }

    #[test]
    fn redact_handles_complex_password_with_special_chars() {
        assert_eq!(
            redact_database_url("postgres://user:p@ss%40word@host:5432/db"),
            "postgres://****@host:5432/db"
        );
    }

    // ── is_valid_attachments_policy ──

    #[test]
    fn valid_attachments_policies_accepted() {
        assert!(is_valid_attachments_policy("auto"));
        assert!(is_valid_attachments_policy("inline"));
        assert!(is_valid_attachments_policy("file"));
        assert!(is_valid_attachments_policy("none"));
    }

    #[test]
    fn invalid_attachments_policies_rejected() {
        assert!(!is_valid_attachments_policy(""));
        assert!(!is_valid_attachments_policy("AUTO"));
        assert!(!is_valid_attachments_policy("Inline"));
        assert!(!is_valid_attachments_policy("always"));
        assert!(!is_valid_attachments_policy("never"));
        assert!(!is_valid_attachments_policy("detach"));
        assert!(!is_valid_attachments_policy(" auto"));
        assert!(!is_valid_attachments_policy("auto "));
    }

    #[test]
    fn register_agent_retryable_errors_cover_busy_and_lock_paths() {
        assert!(is_register_retryable(
            &mcp_agent_mail_db::DbError::ResourceBusy("busy".into())
        ));
        assert!(is_register_retryable(&mcp_agent_mail_db::DbError::Sqlite(
            "database is locked".into()
        )));
        assert!(is_register_retryable(&mcp_agent_mail_db::DbError::Pool(
            "database is busy".into()
        )));
        assert!(!is_register_retryable(
            &mcp_agent_mail_db::DbError::NotFound {
                entity: "agent",
                identifier: "BlueLake".into(),
            }
        ));
    }

    #[test]
    fn register_agent_retry_sleep_ms_stays_within_expected_jitter_window() {
        let first_attempt = register_agent_retry_sleep_ms(0, 42);
        assert!((400..=600).contains(&first_attempt));

        let fourth_attempt = register_agent_retry_sleep_ms(3, 999_999_999);
        assert!((1600..=2400).contains(&fourth_attempt));
    }

    // ── Response type serialization ──

    #[test]
    fn health_check_response_serializes() {
        let r = HealthCheckResponse {
            status: "ok".into(),
            health_level: "green".into(),
            environment: "development".into(),
            http_host: "0.0.0.0".into(),
            http_port: 8765,
            database_url: "sqlite:///data/test.db".into(),
            storage_root: "/data".into(),
            sqlite_autocommit_write_mode: "mvcc_concurrent".into(),
            mvcc_retries: None,
            semantic_readiness: SemanticReadinessResponse {
                status: "ok".into(),
                detail: "aligned".into(),
                archive_message_gap: Some(0),
            },
            pool_utilization: None,
            timeout_diagnostics: test_timeout_diagnostics(),
            lock_activity: mcp_agent_mail_core::lock_order::LockActivitySnapshot::default(),
            queues: None,
            disk: None,
            retention: None,
            integrity: None,
            lexical_backfill: None,
            circuit_breakers: None,
            semantic_indexing: None,
            two_tier_indexing: None,
            recovery: None,
            verdicts: green_test_verdicts(),
            failing_verdicts: vec![],
            health_level_contributors: vec![],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["semantic_readiness"]["status"], "ok");
        assert_eq!(json["http_port"], 8765);
        assert_eq!(json["storage_root"], "/data");
        assert_eq!(json["timeout_diagnostics"]["client_deadline_ms"], 30_000);
        assert_eq!(json["verdicts"]["db_health"]["status"], "green");
    }

    #[test]
    fn project_response_serializes() {
        let r = ProjectResponse {
            id: 1,
            slug: "data-projects-test".into(),
            human_key: "/data/projects/test".into(),
            created_at: "2026-02-06T00:00:00Z".into(),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["id"], 1);
        assert_eq!(json["slug"], "data-projects-test");
        assert_eq!(json["human_key"], "/data/projects/test");
    }

    #[test]
    fn agent_response_serializes_all_fields() {
        let r = AgentResponse {
            id: 42,
            name: "BlueLake".into(),
            program: "claude-code".into(),
            model: "opus-4.5".into(),
            task_description: "Testing".into(),
            inception_ts: "2026-02-06T00:00:00Z".into(),
            last_active_ts: "2026-02-06T01:00:00Z".into(),
            project_id: 1,
            attachments_policy: "auto".into(),
            reaper_exempt: false,
            capabilities: DEFAULT_AGENT_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            registration_token: None,
            registration_token_returned: None,
            retired_at: None,
            deregistered_at: None,
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["name"], "BlueLake");
        assert_eq!(json["program"], "claude-code");
        assert_eq!(json["attachments_policy"], "auto");
        assert_eq!(json["id"], 42);
        assert_eq!(json["project_id"], 1);
        assert!(json["capabilities"].as_array().unwrap().len() >= 4);
    }

    #[test]
    fn agent_response_round_trips() {
        let original = AgentResponse {
            id: 42,
            name: "BlueLake".into(),
            program: "claude-code".into(),
            model: "opus-4.5".into(),
            task_description: "Testing".into(),
            inception_ts: "2026-02-06T00:00:00Z".into(),
            last_active_ts: "2026-02-06T01:00:00Z".into(),
            project_id: 1,
            attachments_policy: "auto".into(),
            reaper_exempt: false,
            capabilities: DEFAULT_AGENT_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            registration_token: None,
            registration_token_returned: None,
            retired_at: None,
            deregistered_at: None,
        };
        let json_str = serde_json::to_string(&original).unwrap();
        let deserialized: AgentResponse = serde_json::from_str(&json_str).unwrap();
        assert_eq!(deserialized.name, original.name);
        assert_eq!(deserialized.id, original.id);
        assert_eq!(deserialized.program, original.program);
    }

    #[test]
    fn whois_response_flattens_agent_fields() {
        let r = WhoisResponse {
            agent: AgentResponse {
                id: 1,
                name: "RedFox".into(),
                program: "codex-cli".into(),
                model: "gpt-5".into(),
                task_description: String::new(),
                inception_ts: "2026-02-06T00:00:00Z".into(),
                last_active_ts: "2026-02-06T00:00:00Z".into(),
                project_id: 1,
                attachments_policy: "auto".into(),
                reaper_exempt: false,
                capabilities: DEFAULT_AGENT_CAPABILITIES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                registration_token: None,
                registration_token_returned: None,
                retired_at: None,
                deregistered_at: None,
            },
            recent_commits: vec![CommitInfo {
                hexsha: "abc123".into(),
                summary: "test commit".into(),
                authored_ts: "2026-02-06T00:00:00Z".into(),
            }],
            recent_commits_truncated: None,
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        // Agent fields are flattened into the top level
        assert_eq!(json["name"], "RedFox");
        assert_eq!(json["program"], "codex-cli");
        // Commits are nested
        assert_eq!(json["recent_commits"][0]["hexsha"], "abc123");
        assert!(json.get("recent_commits_truncated").is_none());
    }

    #[test]
    fn whois_response_empty_commits_array() {
        let r = WhoisResponse {
            agent: AgentResponse {
                id: 1,
                name: "BlueLake".into(),
                program: "claude-code".into(),
                model: "opus-4.5".into(),
                task_description: String::new(),
                inception_ts: String::new(),
                last_active_ts: String::new(),
                project_id: 1,
                attachments_policy: "none".into(),
                reaper_exempt: false,
                capabilities: DEFAULT_AGENT_CAPABILITIES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                registration_token: None,
                registration_token_returned: None,
                retired_at: None,
                deregistered_at: None,
            },
            recent_commits: vec![],
            recent_commits_truncated: Some(true),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(
            json["recent_commits"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
        assert_eq!(json["recent_commits_truncated"], true);
    }

    // ── Path validation (ensure_project logic) ──

    #[test]
    fn absolute_paths_detected() {
        assert!(Path::new("/data/projects/test").is_absolute());
        assert!(Path::new("/").is_absolute());
        assert!(Path::new("/home/user/.config").is_absolute());
    }

    #[test]
    fn relative_paths_detected() {
        assert!(!Path::new("data/projects/test").is_absolute());
        assert!(!Path::new("./test").is_absolute());
        assert!(!Path::new("test").is_absolute());
        assert!(!Path::new("").is_absolute());
    }

    // ── Agent name validation (from core) ──

    #[test]
    fn valid_agent_names_accepted() {
        use mcp_agent_mail_core::models::is_valid_agent_name;
        assert!(is_valid_agent_name("BlueLake"));
        assert!(is_valid_agent_name("RedFox"));
        assert!(is_valid_agent_name("GoldHawk"));
        assert!(is_valid_agent_name("blue_lake"));
        assert!(is_valid_agent_name("app-x-refactor"));
        assert!(is_valid_agent_name("API.review_2"));
    }

    #[test]
    fn invalid_agent_names_rejected() {
        use mcp_agent_mail_core::models::is_valid_agent_name;
        assert!(!is_valid_agent_name(""));
        assert!(!is_valid_agent_name("blue..lake")); // notification path guard
        assert!(!is_valid_agent_name("123"));
        assert!(!is_valid_agent_name("Blue Lake")); // space not allowed
        assert!(!is_valid_agent_name("EaglePeak")); // eagle is a noun, not adjective
        assert!(!is_valid_agent_name("BraveLion")); // brave not in adjective list
        assert!(!is_valid_agent_name("x")); // too short
    }

    // ── Whitespace trimming for program/model ──

    #[test]
    fn whitespace_only_program_is_empty_after_trim() {
        assert_eq!("".trim(), "");
        assert_eq!("  ".trim(), "");
        assert_eq!("\t".trim(), "");
        assert_ne!("claude-code".trim(), "");
    }

    #[test]
    fn whitespace_only_model_is_empty_after_trim() {
        assert_eq!("".trim(), "");
        assert_eq!("  ".trim(), "");
        assert_ne!("opus-4.5".trim(), "");
    }

    // -----------------------------------------------------------------------
    // Tool validation rule tests (br-2841)
    // -----------------------------------------------------------------------

    // ── ensure_project validation ──

    #[test]
    fn ensure_project_rejects_relative_path() {
        // ensure_project requires absolute paths (starts with '/')
        let key = "relative/path/to/project";
        assert!(!Path::new(key).is_absolute());
    }

    #[test]
    fn ensure_project_rejects_empty_key() {
        assert!(!Path::new("").is_absolute());
    }

    #[test]
    fn ensure_project_accepts_root_path() {
        assert!(Path::new("/").is_absolute());
    }

    #[test]
    fn ensure_project_accepts_deeply_nested_path() {
        assert!(Path::new("/a/b/c/d/e/f/g").is_absolute());
    }

    #[test]
    fn path_has_ephemeral_root_detects_common_temp_locations() {
        use mcp_agent_mail_core::ephemeral::path_has_ephemeral_root;
        assert!(path_has_ephemeral_root(Path::new("/tmp/test-project")));
        assert!(path_has_ephemeral_root(Path::new("/var/tmp/test-project")));
        assert!(path_has_ephemeral_root(Path::new(
            "/private/tmp/test-project"
        )));
        assert!(path_has_ephemeral_root(Path::new(
            "/var/folders/aa/bb/T/test-project"
        )));
        assert!(path_has_ephemeral_root(Path::new("/dev/shm/test-session")));
        assert!(!path_has_ephemeral_root(Path::new(
            "/data/projects/not-temporary"
        )));
    }

    #[test]
    fn ephemeral_reroute_redirects_tmp_projects() {
        let config = Config {
            storage_root: mcp_agent_mail_core::config::default_storage_root_path(),
            allow_ephemeral_projects_in_default_storage: false,
            ephemeral_mode: mcp_agent_mail_core::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        let rerouted = mcp_agent_mail_core::compute_ephemeral_storage_root(
            Path::new("/tmp/test-project"),
            &config,
        );
        let error = require_project_mailbox(&config, "/tmp/test-project").unwrap_err();
        assert!(error.message.contains("isolated mailbox"));
        assert!(
            rerouted.is_some(),
            "tmp project should trigger auto-reroute"
        );
        let rerouted = rerouted.unwrap();
        assert_ne!(rerouted, config.storage_root);
        assert!(
            rerouted.to_string_lossy().contains(".am-ephemeral"),
            "rerouted path should be under .am-ephemeral"
        );
    }

    #[test]
    fn ephemeral_reroute_skips_custom_storage_roots() {
        let config = Config {
            storage_root: PathBuf::from("/tmp/custom-storage-root"),
            allow_ephemeral_projects_in_default_storage: false,
            ..Config::default()
        };

        let rerouted = mcp_agent_mail_core::compute_ephemeral_storage_root(
            Path::new("/tmp/test-project"),
            &config,
        );
        require_project_mailbox(&config, "/tmp/test-project").unwrap();
        assert!(
            rerouted.is_none(),
            "custom storage root should skip auto-reroute"
        );
    }

    #[test]
    fn ephemeral_reroute_respects_deny_mode() {
        let config = Config {
            storage_root: mcp_agent_mail_core::config::default_storage_root_path(),
            ephemeral_mode: mcp_agent_mail_core::ephemeral::EphemeralMode::Deny,
            ..Config::default()
        };

        // Deny mode treats all contexts as production, so no reroute
        let rerouted = mcp_agent_mail_core::compute_ephemeral_storage_root(
            Path::new("/tmp/test-project"),
            &config,
        );
        assert!(require_project_mailbox(&config, "/tmp/test-project").is_err());
        assert!(rerouted.is_none(), "deny mode should skip auto-reroute");
    }

    #[test]
    fn ephemeral_reroute_deterministic_hash() {
        let config = Config {
            storage_root: mcp_agent_mail_core::config::default_storage_root_path(),
            ephemeral_mode: mcp_agent_mail_core::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        let root_for = |key: &str| {
            mcp_agent_mail_core::compute_ephemeral_storage_root(Path::new(key), &config)
        };
        let r1 = root_for("/tmp/test-project");
        let r2 = root_for("/tmp/test-project");
        assert_eq!(
            r1, r2,
            "same project path should produce the same isolated root"
        );

        let r3 = root_for("/tmp/different-project");
        assert_ne!(
            r1, r3,
            "different project paths should produce different isolated roots"
        );
    }

    #[test]
    fn ephemeral_reroute_uses_custom_ephemeral_root() {
        let config = Config {
            storage_root: mcp_agent_mail_core::config::default_storage_root_path(),
            ephemeral_mode: mcp_agent_mail_core::ephemeral::EphemeralMode::Auto,
            ephemeral_root: Some(PathBuf::from("/dev/shm/my-ephemeral")),
            ..Config::default()
        };

        let rerouted = mcp_agent_mail_core::compute_ephemeral_storage_root(
            Path::new("/tmp/test-project"),
            &config,
        );
        assert!(rerouted.is_some());
        let root = rerouted.unwrap();
        assert!(
            root.starts_with("/dev/shm/my-ephemeral"),
            "rerouted path should be under custom ephemeral root, got: {root:?}"
        );
    }

    #[test]
    fn ephemeral_reroute_skips_production_paths() {
        let config = Config {
            storage_root: mcp_agent_mail_core::config::default_storage_root_path(),
            ephemeral_mode: mcp_agent_mail_core::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        // `cargo test` itself sets `RUST_TEST_THREADS`, which is a high-
        // confidence ephemeral signal, so going through
        // `compute_ephemeral_storage_root` (which consults the real process
        // env via `std_env_lookup`) would classify every test run as
        // ephemeral regardless of the project path. Drive
        // `compute_ephemeral_storage_root_with_env` directly with an empty
        // env lookup so only the path-based signals can fire, which is the
        // actual contract this test is asserting.
        let empty_env = |_: &str| None;
        let isolated = mcp_agent_mail_core::config::compute_ephemeral_storage_root_with_env(
            std::path::Path::new("/data/projects/real-project"),
            &config,
            &empty_env,
        );
        assert!(
            isolated.is_none(),
            "production path should not trigger auto-reroute"
        );
    }

    // ── Agent name validation extended ──

    #[test]
    fn agent_name_validation_case_insensitive() {
        use mcp_agent_mail_core::models::is_valid_agent_name;
        // Validation is case-insensitive (lowercases before checking)
        assert!(is_valid_agent_name("BlueLake"));
        assert!(is_valid_agent_name("bluelake"));
        assert!(is_valid_agent_name("BLUELAKE"));
        assert!(is_valid_agent_name("bLuElAkE"));
    }

    #[test]
    fn agent_name_numbers_only_rejected() {
        use mcp_agent_mail_core::models::is_valid_agent_name;
        assert!(!is_valid_agent_name("12345"));
    }

    #[test]
    fn agent_name_separators_follow_explicit_id_contract() {
        use mcp_agent_mail_core::models::is_valid_agent_name;
        // Safe explicit task IDs are distinct from generated vocabulary names.
        for name in ["Blue-Lake", "Blue_Lake", "Blue.Lake"] {
            assert!(is_valid_agent_name(name), "safe explicit ID: {name}");
        }
        for name in [
            "Blue@Lake",
            "Blue/Lake",
            "Blue\\Lake",
            "Blue..Lake",
            "Blue.",
            "-BlueLake",
            "CON.txt",
            "agent_name",
        ] {
            assert!(!is_valid_agent_name(name), "unsafe explicit ID: {name}");
        }
    }

    #[test]
    fn agent_name_descriptive_names_rejected() {
        use mcp_agent_mail_core::models::is_valid_agent_name;
        // These look like agent names but use invalid adjectives/nouns
        assert!(!is_valid_agent_name("BackendHarmonizer"));
        assert!(!is_valid_agent_name("DatabaseMigrator"));
        assert!(!is_valid_agent_name("UIRefactorer"));
    }

    // ── Attachments policy validation extended ──

    #[test]
    fn attachments_policy_all_valid_values() {
        for policy in &["auto", "inline", "file", "none"] {
            assert!(
                is_valid_attachments_policy(policy),
                "Policy '{policy}' should be valid"
            );
        }
    }

    #[test]
    fn attachments_policy_boundary_values() {
        // Near-misses and common mistakes
        assert!(!is_valid_attachments_policy("auto\n"));
        assert!(!is_valid_attachments_policy("\nauto"));
        assert!(!is_valid_attachments_policy("auto\0"));
        assert!(!is_valid_attachments_policy("inlined"));
        assert!(!is_valid_attachments_policy("files"));
    }

    // ── us_to_ms_ceil correctness ──

    #[test]
    fn us_to_ms_ceil_rounds_up() {
        assert_eq!(us_to_ms_ceil(0), 0);
        assert_eq!(us_to_ms_ceil(1), 1); // 1µs → 1ms (rounded up)
        assert_eq!(us_to_ms_ceil(999), 1); // 999µs → 1ms
        assert_eq!(us_to_ms_ceil(1000), 1); // exactly 1ms
        assert_eq!(us_to_ms_ceil(1001), 2); // 1001µs → 2ms
        assert_eq!(us_to_ms_ceil(1500), 2); // 1.5ms → 2ms
        assert_eq!(us_to_ms_ceil(2000), 2); // exactly 2ms
    }

    #[test]
    fn us_to_ms_ceil_handles_max() {
        // Should not overflow/panic with u64::MAX
        let result = us_to_ms_ceil(u64::MAX);
        // u64::MAX.saturating_add(999) → u64::MAX; u64::MAX / 1000 = 18446744073709551
        assert!(result > 0);
    }

    #[test]
    fn coalescer_tail_latency_never_leaves_health_green_past_its_bound() {
        use mcp_agent_mail_core::HealthLevel;
        use mcp_agent_mail_core::metrics::StorageMetricsSnapshot;

        let mut storage = StorageMetricsSnapshot::default();
        storage.commit_queue_latency_recent_us.count = 1;
        storage.commit_queue_latency_recent_us.p99 = 14_999_999;
        assert_eq!(
            coalescer_latency_health_level(&storage, 15_000),
            HealthLevel::Green
        );
        storage.commit_queue_latency_recent_us.p99 = 15_000_000;
        assert_eq!(
            coalescer_latency_health_level(&storage, 15_000),
            HealthLevel::Yellow
        );
        storage.commit_queue_latency_recent_us.p99 = 30_000_000;
        assert_eq!(
            coalescer_latency_health_level(&storage, 15_000),
            HealthLevel::Red
        );
    }

    #[test]
    fn coalescer_lifetime_tail_does_not_keep_idle_health_red() {
        use mcp_agent_mail_core::HealthLevel;
        use mcp_agent_mail_core::metrics::{GlobalMetrics, RecentHistogramSnapshot};

        let metrics = GlobalMetrics::default();
        metrics.storage.commit_queue_latency_us.record(33_000_000);
        let mut storage = metrics.snapshot().storage;
        assert_eq!(storage.commit_pending_requests, 0);
        assert_eq!(
            coalescer_latency_health_level(&storage, 15_000),
            HealthLevel::Red
        );

        storage.commit_queue_latency_recent_us = RecentHistogramSnapshot {
            window_secs: storage.commit_queue_latency_recent_us.window_secs,
            ..RecentHistogramSnapshot::default()
        };
        assert!(storage.commit_queue_latency_us.p99 >= 30_000_000);
        assert_eq!(
            coalescer_latency_health_level(&storage, 15_000),
            HealthLevel::Green
        );
    }

    #[test]
    fn timeout_diagnostics_expose_blocking_dispatch_when_pool_is_idle() {
        let response = timeout_diagnostics_response(
            &mcp_agent_mail_core::metrics::TimeoutDiagnosticsSnapshot {
                client_deadline_us: 30_000_000,
                stage: mcp_agent_mail_core::metrics::TimeoutStage::BlockingDispatch,
                stage_exceeded_budget: false,
                p99_window_secs: mcp_agent_mail_core::metrics::RECENT_WINDOW_SECS,
                pool_acquire_p99_us: 0,
                database_write_p99_us: 0,
                archive_wbq_p99_us: 0,
                archive_commit_queue_p99_us: 16_778_000,
                git_commit_p99_us: 450_000,
                archive_fence_wait_us: 0,
                blocking_dispatch: mcp_agent_mail_core::metrics::BlockingDispatchMetricsSnapshot {
                    inflight: 1,
                    zombies: 0,
                    zombies_expired: 0,
                    zombies_expired_total: 0,
                    timeouts_total: 1,
                },
            },
            15_000,
        );

        assert_eq!(response.contended_path, "blocking_dispatch_unattributed");
        assert_eq!(response.pool_acquire_p99_ms, 0);
        assert_eq!(response.blocking_dispatch_inflight, 1);
        assert_eq!(response.archive_commit_queue_p99_ms, 16_778);
        assert_eq!(response.git_commit_p99_ms, 450);
        assert_eq!(
            response.p99_window_secs,
            mcp_agent_mail_core::metrics::RECENT_WINDOW_SECS
        );
    }

    #[test]
    fn percentage_clamped_handles_large_values() {
        assert_eq!(percentage_clamped(0, 0), 0);
        assert_eq!(percentage_clamped(50, 100), 50);
        assert_eq!(percentage_clamped(u64::MAX, u64::MAX), 100);
        assert_eq!(percentage_clamped(u64::MAX, 1), 100);
    }

    // ── Response serialization — optional fields omitted ──

    #[test]
    fn health_check_omits_optional_null_fields() {
        let r = HealthCheckResponse {
            status: "ok".into(),
            health_level: "green".into(),
            environment: "test".into(),
            http_host: "localhost".into(),
            http_port: 8765,
            database_url: "sqlite:///:memory:".into(),
            storage_root: "/tmp/agent-mail-test".into(),
            sqlite_autocommit_write_mode: "not_observed".into(),
            mvcc_retries: None,
            semantic_readiness: SemanticReadinessResponse {
                status: "ok".into(),
                detail: "memory".into(),
                archive_message_gap: None,
            },
            pool_utilization: None,
            timeout_diagnostics: test_timeout_diagnostics(),
            lock_activity: mcp_agent_mail_core::lock_order::LockActivitySnapshot::default(),
            queues: None,
            disk: None,
            retention: None,
            integrity: None,
            lexical_backfill: None,
            circuit_breakers: None,
            semantic_indexing: None,
            two_tier_indexing: None,
            recovery: None,
            verdicts: green_test_verdicts(),
            failing_verdicts: vec![],
            health_level_contributors: vec![],
        };
        // Assert on the top-level KEYS, not substrings: verdict labels in the
        // always-present `verdicts` array legitimately mention these words
        // (e.g. the integrity verdict), which a substring check would
        // misread as the optional block being serialized.
        let value: serde_json::Value = serde_json::to_value(&r).unwrap();
        let object = value.as_object().expect("health response object");
        for key in [
            "pool_utilization",
            "queues",
            "disk",
            "retention",
            "integrity",
            "lexical_backfill",
            "circuit_breakers",
            "semantic_indexing",
            "two_tier_indexing",
            "recovery",
        ] {
            assert!(
                !object.contains_key(key),
                "optional null field {key} must be omitted"
            );
        }
    }

    /// br-kp1in.17: descriptor headroom and a rising floor raise `health_level`.
    #[test]
    fn descriptor_health_level_grades_headroom_and_a_rising_floor() {
        use mcp_agent_mail_core::HealthLevel;
        assert_eq!(descriptor_health_level(Some(95), false), HealthLevel::Red);
        assert_eq!(descriptor_health_level(Some(90), true), HealthLevel::Red);
        assert_eq!(
            descriptor_health_level(Some(70), false),
            HealthLevel::Yellow
        );
        assert_eq!(descriptor_health_level(Some(69), false), HealthLevel::Green);
        assert_eq!(descriptor_health_level(Some(5), true), HealthLevel::Yellow);
        assert_eq!(descriptor_health_level(None, false), HealthLevel::Green);
        assert_eq!(descriptor_health_level(None, true), HealthLevel::Yellow);

        let snapshot = mcp_agent_mail_core::FdMetricsSnapshot {
            soft_limit: Some(2048),
            hard_limit: Some(1_048_576),
            open_fds: Some(1900),
            utilization_pct: Some(92),
        };
        let growth = mcp_agent_mail_core::DescriptorFloorGrowth {
            floors: vec![1500, 1600, 1700],
            observed_span_us: 3_600_000_000,
            per_hour: 200,
        };
        let detail = descriptor_health_detail(&snapshot, Some(&growth));
        assert!(
            detail.starts_with("1900 open of soft limit 2048 (92%);"),
            "{detail}"
        );
        assert!(detail.contains("possible descriptor leak"), "{detail}");
        assert!(
            detail.contains("exhaustion in 2664s if observed growth continues"),
            "{detail}"
        );
        let unknown_limit = mcp_agent_mail_core::FdMetricsSnapshot {
            soft_limit: None,
            ..snapshot
        };
        assert!(!descriptor_health_detail(&unknown_limit, Some(&growth)).contains("exhaustion"));
        let no_estimate = descriptor_health_detail(&snapshot, None);
        assert!(
            no_estimate.ends_with("no current descriptor floor growth estimate"),
            "{no_estimate}"
        );
        assert!(!no_estimate.contains("exhaustion"), "{no_estimate}");
    }

    #[test]
    fn lock_wait_health_uses_live_wait_age_and_never_clears_partial_evidence() {
        use mcp_agent_mail_core::HealthLevel;
        use mcp_agent_mail_core::lock_order::{
            LOCK_WAIT_STALL_THRESHOLD, LockActivity, LockActivitySnapshot,
        };

        let threshold_ns = u64::try_from(LOCK_WAIT_STALL_THRESHOLD.as_nanos()).unwrap();
        let mut snapshot = LockActivitySnapshot {
            available: true,
            locks: vec![LockActivity {
                instance_id: 71,
                lock_name: "StorageCommitQueue".into(),
                rank: 60,
                holder_count: 0,
                waiter_count: 1,
                oldest_observed_wait_ns: threshold_ns - 1,
                holders: vec![],
                waiters: vec![],
                omitted_participants: 1,
            }],
            ..LockActivitySnapshot::default()
        };
        // Missing participant detail is not a green certificate, even when
        // the observed wait has not yet crossed the critical threshold.
        assert_eq!(
            lock_wait_health_verdict(&snapshot).level(),
            HealthLevel::Yellow
        );
        snapshot.locks[0].oldest_observed_wait_ns = threshold_ns;
        let stalled = lock_wait_health_verdict(&snapshot);
        assert_eq!(stalled.level(), HealthLevel::Red);
        assert!(stalled.critical);
        assert!(stalled.detail.contains("StorageCommitQueue#71"));
        assert!(stalled.detail.contains("coverage_complete=false"));
        snapshot.busy_instances = 1;
        assert_eq!(
            lock_wait_health_verdict(&snapshot).level(),
            HealthLevel::Red
        );

        snapshot.locks[0].waiter_count = 0;
        snapshot.locks[0].oldest_observed_wait_ns = u64::MAX;
        snapshot.locks[0].omitted_participants = 0;
        assert_eq!(
            lock_wait_health_verdict(&snapshot).level(),
            HealthLevel::Yellow
        );
        snapshot.busy_instances = 0;
        assert_eq!(
            lock_wait_health_verdict(&snapshot).level(),
            HealthLevel::Green
        );
        snapshot.available = false;
        assert_eq!(
            lock_wait_health_verdict(&snapshot).level(),
            HealthLevel::Yellow
        );
        snapshot.available = true;
        snapshot.omitted_active_instances = 1;
        assert_eq!(
            lock_wait_health_verdict(&snapshot).level(),
            HealthLevel::Yellow
        );
        snapshot.omitted_active_instances = 0;
        snapshot.registrations_dropped = 1;
        assert_eq!(
            lock_wait_health_verdict(&snapshot).level(),
            HealthLevel::Yellow
        );
    }

    #[test]
    fn health_check_exposes_real_blocked_lock_without_acquiring_it() {
        use mcp_agent_mail_core::lock_order::{LockLevel, OrderedMutex, lock_activity_snapshot};
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};

        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = tempfile::tempdir().unwrap();
        let database_url = format!("sqlite:///{}", root.path().join("health.sqlite3").display());
        let storage_root = root.path().join("archive");
        std::fs::create_dir(&storage_root).unwrap();
        let response = with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &database_url),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
            ],
            || {
                Config::reset_cached();
                // Acquire the test's environment authority before starting
                // the bounded held-lock interval. Parallel fixture setup must
                // not spend that interval waiting for the environment lock.
                let lock = Arc::new(OrderedMutex::new(
                    LockLevel::StorageCommitQueue,
                    "protected data must not appear in health",
                ));
                let (ready_tx, ready_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                let owner_lock = Arc::clone(&lock);
                let owner = std::thread::Builder::new()
                    .name("health-lock-owner".into())
                    .spawn(move || {
                        let _held = owner_lock.lock();
                        ready_tx.send(()).unwrap();
                        let _ = release_rx.recv_timeout(Duration::from_secs(20));
                    })
                    .unwrap();
                ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let waiter = std::thread::Builder::new()
                    .name("health-lock-waiter".into())
                    .spawn(move || drop(lock.lock()))
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                let observed = loop {
                    if lock_activity_snapshot().locks.iter().any(|activity| {
                        activity.waiters.iter().any(|participant| {
                            participant.thread_name.as_deref() == Some("health-lock-waiter")
                        })
                    }) {
                        break true;
                    }
                    if Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                };
                let response = health_check(&McpContext::new(Cx::for_testing(), 1));
                let _ = release_tx.send(());
                owner.join().unwrap();
                waiter.join().unwrap();
                assert!(observed, "real waiter never entered live lock tracking");
                response
            },
        );
        let response = response.expect("health must return while the application lock is held");
        assert!(!response.contains("protected data must not appear in health"));
        let value: serde_json::Value = serde_json::from_str(&response).unwrap();
        let activity = value["lock_activity"]["locks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|lock| {
                lock["waiters"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|waiter| waiter["thread_name"] == "health-lock-waiter")
            })
            .expect("health must carry the real waiter");
        assert_eq!(activity["holder_count"], 1);
        assert_eq!(activity["waiter_count"], 1);
        assert_eq!(activity["holders"][0]["thread_name"], "health-lock-owner");
        assert!(
            value["health_level_contributors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|contributor| contributor["name"] == "lock_waits")
        );
    }

    #[test]
    fn health_check_retention_block_serializes_null_free() {
        // GH#210: the retention block is compact and null-free — zero
        // categories are absent from the map and an unknown live-DB size is
        // omitted rather than serialized as null.
        let r = RetentionHealthResponse {
            resident_bytes: 630,
            resident_bytes_by_category: [
                ("corrupt_quarantine".to_string(), 500_u64),
                ("stale_artifact".to_string(), 40),
                ("direct_backup".to_string(), 60),
                ("reclaimable_staging".to_string(), 30),
            ]
            .into_iter()
            .collect(),
            reclaimable_staging_bytes: 30,
            reclaimable_bytes: 540,
            live_database_bytes: None,
            reclaimable_attention: true,
            resident_attention: true,
            automatic_backup_staging: Some(BackupStagingHealthResponse {
                retained_artifacts: 0,
                retained_bytes: 0,
                projected_bytes: 128,
                artifact_limit: 3,
                byte_limit: 512 * 1024 * 1024,
                refusal: None,
            }),
        };
        let value = serde_json::to_value(&r).unwrap();
        let object = value.as_object().expect("retention object");
        assert!(!object.contains_key("live_database_bytes"));
        assert_eq!(value["resident_bytes"], 630);
        assert_eq!(value["reclaimable_attention"], true);
        assert_eq!(value["resident_attention"], true);
        assert_eq!(value["resident_bytes_by_category"]["stale_artifact"], 40);
        assert!(
            value["resident_bytes_by_category"]
                .get("forensic_bundle")
                .is_none(),
            "zero categories must be absent, not null"
        );
        assert!(
            !value.to_string().contains("null"),
            "retention block must be null-free: {value}"
        );
    }

    #[test]
    fn health_check_detects_unarchived_messages_even_with_an_empty_archive() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("mailbox");
        std::fs::create_dir_all(&storage_root).expect("create storage root");
        let db_path = storage_root.join("storage.sqlite3");
        let config = Config {
            database_url: format!("sqlite:///{}", db_path.display()),
            storage_root: storage_root.clone(),
            ..Config::default()
        };
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'gap-project', '/gap-project', 1);\n\
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts) VALUES (1, 1, 'BlueLake', 'test', 'test', 1, 1);\n\
             INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts, attachments, recipients_json) VALUES (1, 1, 1, 'Persisted', 'body', 1, '[]', '{\"to\":[],\"cc\":[],\"bcc\":[]}');"
        ).expect("persist a message before its archive copy");
        drop(conn);

        let mut observed_generation = None;
        let before = health_check_semantic_readiness(&config, &mut observed_generation);
        assert_eq!(before.status, "ok", "{}", before.detail);
        assert_eq!(before.archive_message_gap, Some(1));
        assert!(
            observed_generation.is_none(),
            "health probes must not seed an empty database identity"
        );
        let verdicts = compute_health_verdicts(
            &config,
            true,
            &before,
            &healthy_integrity_metrics(),
            None,
            false,
        );
        assert_eq!(verdicts.archive_db_parity.status, "yellow");

        let project = storage_root.join("projects/gap-project");
        let messages = project.join("messages/2026/10");
        std::fs::create_dir_all(&messages).expect("create canonical directory");
        std::fs::write(
            project.join("project.json"),
            r#"{"slug":"gap-project","human_key":"/gap-project"}"#,
        )
        .expect("write project metadata");
        std::fs::write(
            messages.join("2026-10-01T00-00-00Z__persisted__1.md"),
            "---json\n{\"id\":1,\"from\":\"BlueLake\",\"to\":[],\"subject\":\"Persisted\",\"importance\":\"normal\",\"created_ts\":\"2026-10-01T00:00:00Z\"}\n---\n\nbody\n",
        ).expect("materialize canonical message");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("reopen db");
        conn.execute_raw(
            "INSERT INTO db_identity (singleton, generation_id) VALUES (0, 'health-gap-generation')",
        )
        .expect("seed the existing database identity independently of health");
        drop(conn);
        let after = health_check_semantic_readiness(&config, &mut observed_generation);
        assert_eq!(after.archive_message_gap, Some(0), "{}", after.detail);
        #[cfg(unix)]
        assert_eq!(
            observed_generation
                .as_ref()
                .map(|probe| probe.generation.token.as_str()),
            Some("health-gap-generation"),
            "inventory counts and the existing generation must be read together"
        );
        #[cfg(not(unix))]
        assert!(
            observed_generation.is_none(),
            "unknown physical file identity must not supply a persistence age"
        );
        let repaired = compute_health_verdicts(
            &config,
            true,
            &after,
            &healthy_integrity_metrics(),
            None,
            false,
        );
        assert_eq!(repaired.archive_db_parity.status, "green");
    }

    #[test]
    fn health_check_reports_error_when_archive_is_ahead_of_sqlite_index() {
        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("stale-health-check.sqlite3");
        let project_dir = storage_root.join("projects").join("ahead-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        let messages_dir = project_dir.join("messages").join("2026").join("04");
        std::fs::create_dir_all(&agent_dir).expect("create agent dir");
        std::fs::create_dir_all(&messages_dir).expect("create messages dir");
        std::fs::write(agent_dir.join("profile.json"), "{}").expect("write agent profile");
        std::fs::write(
            messages_dir.join("2026-04-01T12-00-00Z__hello__7.md"),
            r#"---json
{
  "id": 7,
  "from": "Alice",
  "to": ["Bob"],
  "subject": "Hello",
  "importance": "normal",
  "created_ts": "2026-04-01T12:00:00Z"
}
---

body
"#,
        )
        .expect("write canonical message");

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        drop(conn);

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
            ],
            || {
                Config::reset_cached();
                let ctx = McpContext::new(Cx::for_testing(), 1);
                let response = health_check(&ctx).expect("health_check should serialize");
                let value: serde_json::Value =
                    serde_json::from_str(&response).expect("parse health_check json");
                assert_eq!(value["status"], "error");
                assert_eq!(value["semantic_readiness"]["status"], "fail");
                assert!(
                    value["semantic_readiness"]["detail"]
                        .as_str()
                        .is_some_and(|detail| detail.contains("archive inventory is ahead")),
                    "health_check should surface archive/db drift details: {value}"
                );
            },
        );
    }

    #[test]
    fn health_check_accepts_db_newer_messages_than_metadata_only_archive_drift() {
        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("db-newer-health-check.sqlite3");
        let project_dir = storage_root.join("projects").join("ahead-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        let messages_dir = project_dir.join("messages").join("2026").join("04");
        std::fs::create_dir_all(&agent_dir).expect("create agent dir");
        std::fs::create_dir_all(&messages_dir).expect("create messages dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"ahead-project","human_key":"/ahead-project"}"#,
        )
        .expect("write project metadata");
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"name":"Alice","program":"coder","model":"test","inception_ts":"2026-04-01T00:00:00Z","last_active_ts":"2026-04-01T00:00:01Z"}"#,
        )
        .expect("write agent profile");
        std::fs::write(
            messages_dir.join("2026-04-01T12-00-00Z__hello__1.md"),
            r#"---json
{
  "id": 1,
  "from": "Alice",
  "to": ["Bob"],
  "subject": "Hello",
  "importance": "normal",
  "created_ts": "2026-04-01T12:00:00Z"
}
---

body
"#,
        )
        .expect("write canonical message");

        mcp_agent_mail_db::reconstruct::reconstruct_from_archive(&db_path, &storage_root)
            .expect("reconstruct archive into db");

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts, attachments_policy, contact_policy) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(3),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("BlueLake".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("coder".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("test".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text(String::new()),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(2),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(2),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("auto".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("auto".to_string()),
            ],
        )
        .expect("insert recipient");
        conn.execute_sync(
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments, recipients_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(2),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("t2".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("Second".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("second body".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("normal".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(0),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(2_000_000),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("[]".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text(r#"{"to":["BlueLake"],"cc":[],"bcc":[]}"#.to_string()),
            ],
        )
        .expect("insert newer live message");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind, ack_ts, read_ts) VALUES (?, ?, ?, NULL, NULL)",
            &[
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(2),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(3),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("to".to_string()),
            ],
        )
        .expect("insert message recipient");
        drop(conn);

        let archive_only_project = storage_root.join("projects").join("archive-only-project");
        let archive_only_agent = archive_only_project.join("agents").join("ArchiveGhost");
        std::fs::create_dir_all(&archive_only_agent).expect("create archive-only agent dir");
        std::fs::write(
            archive_only_project.join("project.json"),
            r#"{"slug":"archive-only-project","human_key":"/archive-only-project"}"#,
        )
        .expect("write archive-only project metadata");
        std::fs::write(
            archive_only_agent.join("profile.json"),
            r#"{"name":"ArchiveGhost","program":"coder","model":"test","inception_ts":"2026-04-01T00:00:00Z","last_active_ts":"2026-04-01T00:00:01Z"}"#,
        )
        .expect("write archive-only agent metadata");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
            ],
            || {
                Config::reset_cached();
                let ctx = McpContext::new(Cx::for_testing(), 1);
                let response = health_check(&ctx).expect("health_check should serialize");
                let value: serde_json::Value =
                    serde_json::from_str(&response).expect("parse health_check json");
                assert_eq!(value["semantic_readiness"]["status"], "warn");
                let lexical: mcp_agent_mail_db::search_service::LexicalBackfillHealth =
                    serde_json::from_value(value["lexical_backfill"].clone())
                        .expect("health exposes the admitted daemon's lexical index evidence");
                assert_eq!(
                    lexical,
                    mcp_agent_mail_db::search_service::lexical_backfill_health(
                        &get_authoritative_live_db_pool().expect("existing health pool")
                    )
                );
                let circuits: mcp_agent_mail_db::DbHealthStatus =
                    serde_json::from_value(value["circuit_breakers"].clone())
                        .expect("health exposes the serving process's circuit state");
                assert!(
                    circuits
                        .circuits
                        .iter()
                        .any(|circuit| circuit.subsystem == "db")
                );
                assert!(
                    value["semantic_readiness"]["detail"]
                        .as_str()
                        .is_some_and(|detail| !detail.contains("archive inventory is ahead")),
                    "health_check should not false-fail on metadata-only archive drift when the DB has newer messages: {value}"
                );
                // br-kp1in.23: the DB-ahead gap is stated as a number, never
                // as "aligned".
                let detail = value["semantic_readiness"]["detail"].as_str().unwrap_or("");
                assert!(
                    detail.contains("sqlite is ahead of the archive by 1 message(s)")
                        && !detail.contains("aligned"),
                    "health_check must report the absolute DB-archive gap: {value}"
                );
                assert!(
                    value.get("recovery").is_none(),
                    "DB-ahead archive parity drift alone should not advertise recovery: {value}"
                );
            },
        );
    }

    #[test]
    fn health_check_ignores_unrelated_default_archive_overlap() {
        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("custom-health-check.sqlite3");
        let database_url = format!("sqlite:///{}", db_path.display());

        // br-99aih: redirect the *default* storage root into a private tempdir
        // (HOME + XDG_DATA_HOME); an XDG-only override still resolved to the
        // operator's live archive on any host that had run the daemon.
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
                std::fs::write(agent_dir.join("profile.json"), "{}").expect("write agent profile");
                std::fs::write(
                    message_dir.join("2026-04-01T12-00-00Z__archive-only__7.md"),
                    "---json\n{\"id\":7,\"from\":\"Alice\",\"to\":[],\"subject\":\"Archive only\"}\n---\nbody\n",
                )
                .expect("write canonical message");

                let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
                conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                    .expect("init schema");
                conn.query_sync(
                    "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'ahead-project', '/ahead-project', 0)",
                    &[],
                )
                .expect("insert overlapping project");
                drop(conn);

                let ctx = McpContext::new(Cx::for_testing(), 1);
                let response = health_check(&ctx).expect("health_check should serialize");
                let value: serde_json::Value =
                    serde_json::from_str(&response).expect("parse health_check json");
                assert_eq!(value["status"], "ok");
                assert_eq!(value["semantic_readiness"]["status"], "ok");
                assert!(
                    value["semantic_readiness"]["detail"].as_str().is_some_and(
                        |detail| detail.contains("Skipped semantic readiness archive parity")
                    ),
                    "health_check should ignore unrelated default archive overlap for external custom DBs: {value}"
                );
            },
        );
    }

    #[test]
    fn health_check_reports_error_when_project_identity_differs_with_equal_counts() {
        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp
            .path()
            .join("stale-project-identity-health-check.sqlite3");
        let project_dir = storage_root.join("projects").join("archive-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        std::fs::create_dir_all(&agent_dir).expect("create agent dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"archive-project","human_key":"/archive-project"}"#,
        )
        .expect("write project metadata");
        std::fs::write(agent_dir.join("profile.json"), "{}").expect("write agent profile");

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (?1, ?2, ?3, ?4)",
            &[
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("wrong-project".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("/wrong-project".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(1),
            ],
        )
        .expect("insert wrong project");
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts, attachments_policy, contact_policy) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            &[
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("Alice".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("coder".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("test".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text(String::new()),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel_core::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("auto".to_string()),
                mcp_agent_mail_db::sqlmodel_core::Value::Text("auto".to_string()),
            ],
        )
        .expect("insert agent");
        drop(conn);

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
            ],
            || {
                Config::reset_cached();
                let ctx = McpContext::new(Cx::for_testing(), 1);
                let response = health_check(&ctx).expect("health_check should serialize");
                let value: serde_json::Value =
                    serde_json::from_str(&response).expect("parse health_check json");
                assert_eq!(value["status"], "error");
                assert_eq!(value["semantic_readiness"]["status"], "fail");
                assert!(
                    value["semantic_readiness"]["detail"]
                        .as_str()
                        .is_some_and(|detail| {
                            detail.contains(
                                "missing archive project(s) in db: archive-project (/archive-project)"
                            )
                        }),
                    "health_check should surface missing archive project identity: {value}"
                );
            },
        );
    }

    /// br-kp1in.17: every `health_check` names this process's descriptor
    /// headroom among the inputs to `health_level`.
    #[test]
    fn health_check_reports_descriptor_headroom_as_a_level_contributor() {
        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        std::fs::create_dir_all(&storage_root).expect("create storage root");
        let db_path = temp.path().join("descriptor-health.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
            ],
            || {
                Config::reset_cached();
                let ctx = McpContext::new(Cx::for_testing(), 1);
                let response = health_check(&ctx).expect("health_check should serialize");
                let value: serde_json::Value =
                    serde_json::from_str(&response).expect("parse health_check json");
                let contributors = value["health_level_contributors"]
                    .as_array()
                    .expect("contributors array");
                let descriptors = contributors
                    .iter()
                    .find(|row| row["name"] == "descriptors")
                    .unwrap_or_else(|| panic!("descriptors contributor missing: {value}"));
                assert_eq!(descriptors["level"], "green", "{descriptors}");
                let detail = descriptors["detail"].as_str().expect("detail");
                assert!(detail.contains(" open of soft limit "), "{detail}");
                assert!(
                    detail.ends_with("no current descriptor floor growth estimate"),
                    "{detail}"
                );
            },
        );
    }

    #[test]
    fn health_check_observes_storage_without_starting_workers() {
        const CASE: &str =
            "identity::tests::health_check_observes_storage_without_starting_workers";
        const CHILD: &str = "AM_TEST_HEALTH_STORAGE_OBSERVER";
        if std::env::var(CHILD).as_deref() != Ok(CASE) {
            // A fresh process makes absence of worker initialization observable,
            // independently of other tests that intentionally start workers.
            let root = tempfile::tempdir().expect("isolated health root");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CASE, "--nocapture"])
                .env(CHILD, CASE)
                .env("STORAGE_ROOT", root.path())
                .output()
                .expect("run isolated health observer");
            assert!(
                output.status.success(),
                "{CASE}:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
            return;
        }

        let root = tempfile::tempdir().expect("health mailbox root");
        let storage_root = root.path().join("archive");
        std::fs::create_dir(&storage_root).unwrap();
        let database_url = format!("sqlite:///{}", root.path().join("health.sqlite3").display());
        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &database_url),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("AM_WBQ_CHANNEL_CAPACITY", "257"),
            ],
            || {
                Config::reset_cached();
                let metrics = mcp_agent_mail_core::global_metrics();
                let assert_not_started = || {
                    assert_eq!(metrics.storage.wbq_capacity.load(), 0);
                    assert_eq!(metrics.storage.commit_soft_cap.load(), 0);
                    assert!(mcp_agent_mail_storage::commit_coalescer_worker_liveness().is_none());
                };
                assert_not_started();
                let ctx = McpContext::new(Cx::for_testing(), 1);
                let missing: serde_json::Value =
                    serde_json::from_str(&health_check(&ctx).unwrap()).unwrap();
                assert_eq!(missing["status"], "error");
                assert_not_started();
                assert_eq!(missing["queues"]["wbq"]["capacity"], 257);
                let configured_soft_cap = missing["queues"]["commit_coalescer"]["soft_cap"]
                    .as_u64()
                    .expect("configured coalescer cap");
                assert!(configured_soft_cap > 0);

                // Bootstrap a real mailbox explicitly; health itself must not
                // create the database or initialize storage workers.
                let runtime = RuntimeBuilder::current_thread().build().unwrap();
                let pool = get_db_pool().unwrap();
                let conn = match runtime.block_on(pool.acquire(ctx.cx())) {
                    Outcome::Ok(conn) => conn,
                    Outcome::Err(error) => panic!("bootstrap acquire failed: {error}"),
                    Outcome::Cancelled(_) => panic!("bootstrap acquire cancelled"),
                    Outcome::Panicked(_) => panic!("bootstrap acquire panicked"),
                };
                drop(conn);
                // The real producer must serialize accepted reconciliation
                // evidence; a fresh caller cannot replace these gauges by zero.
                mcp_agent_mail_db::integrity::record_reconciled_acceptance(
                    mcp_agent_mail_db::CheckKind::Full,
                    425,
                );
                let counters = mcp_agent_mail_db::integrity_metrics();
                assert_eq!(counters.never_written_orphan_pages, 425);
                let healthy: serde_json::Value =
                    serde_json::from_str(&health_check(&ctx).unwrap()).unwrap();
                assert_eq!(healthy["integrity"]["never_written_orphan_pages"], 425);
                assert_eq!(
                    healthy["integrity"]["failures_since_last_ok"],
                    counters.failures_since_last_ok
                );
                assert_eq!(
                    healthy["verdicts"]["db_health"]["status"], "green",
                    "{healthy}"
                );
                assert_not_started();
                assert_eq!(healthy["queues"]["wbq"]["capacity"], 257);
                assert_eq!(
                    healthy["queues"]["commit_coalescer"]["soft_cap"],
                    configured_soft_cap
                );

                // Retiring an uncommittable request must remain observable
                // after the active queue drains, without disabling writes or
                // initializing workers during this read-only health probe.
                assert_eq!(
                    healthy["queues"]["commit_coalescer"]["retired_requests_total"],
                    0
                );
                let inventory = &healthy["queues"]["commit_coalescer"]["repair_inventory"];
                assert_eq!(inventory["record_files"], 0);
                assert_eq!(inventory["complete"], true);
                let journal = storage_root.join(".git/agent-mail-commit-repair");
                assert!(!journal.exists());
                std::fs::create_dir_all(&journal).unwrap();
                let file = format!("{:064x}.json", 42);
                std::fs::write(journal.join(&file), b"private repair details").unwrap();
                let previous = health_check(&ctx).unwrap();
                assert!(!previous.contains("private repair details") && !previous.contains(&file));
                let previous: serde_json::Value = serde_json::from_str(&previous).unwrap();
                let queue = &previous["queues"]["commit_coalescer"];
                assert_eq!(queue["repair_inventory"]["record_files"], 1);
                assert_eq!(queue["retired_requests_total"], 0);
                assert_eq!(queue["drained_total"], 0);
                assert_eq!(queue["pending_requests"], 0);
                assert_eq!(queue["warning"], true);
                assert_ne!(previous["health_level"], "green");
                assert!(!mcp_agent_mail_storage::durability_degraded());
                assert_not_started();
                metrics.storage.commit_retired_requests_total.add(2);
                let retired: serde_json::Value =
                    serde_json::from_str(&health_check(&ctx).unwrap()).unwrap();
                let coalescer = &retired["queues"]["commit_coalescer"];
                assert_eq!(coalescer["retired_requests_total"], 2);
                assert_eq!(coalescer["pending_requests"], 0);
                assert_eq!(coalescer["drained_total"], 0);
                assert_eq!(coalescer["warning"], true);
                assert_ne!(retired["health_level"], "green");
                assert_eq!(retired["status"], healthy["status"]);
                assert!(!mcp_agent_mail_storage::durability_degraded());
                let contributor = retired["health_level_contributors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["name"] == "coalescer_retirements")
                    .expect("retirement health contributor");
                assert_eq!(contributor["level"], "yellow");
                assert!(
                    contributor["detail"]
                        .as_str()
                        .unwrap()
                        .contains("2 commit requests")
                );
                assert!(
                    contributor["detail"]
                        .as_str()
                        .unwrap()
                        .contains("git rev-parse --git-path agent-mail-commit-repair")
                );
                assert_not_started();

                // While every send is refused, health must not stay green.
                metrics.storage.wbq_last_unrecoverable_error_us.set(1);
                let refusing: serde_json::Value =
                    serde_json::from_str(&health_check(&ctx).unwrap()).unwrap();
                metrics.storage.wbq_last_unrecoverable_error_us.set(0);
                assert_eq!(refusing["health_level"], "red");
                let mail_refused = |health: &serde_json::Value| {
                    health["health_level_contributors"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|row| row["name"] == "mail_refused")
                        .cloned()
                };
                assert_eq!(
                    mail_refused(&refusing).expect("refusal contributor")["level"],
                    "red"
                );
                assert!(mail_refused(&retired).is_none());
                assert_not_started();

                // Startup remains explicit and functional. Observational
                // fallback limits must agree with the actual running workers.
                mcp_agent_mail_storage::wbq_start();
                let _ = mcp_agent_mail_storage::get_commit_coalescer();
                assert_eq!(metrics.storage.wbq_capacity.load(), 257);
                assert_eq!(metrics.storage.commit_soft_cap.load(), configured_soft_cap);
                assert!(
                    mcp_agent_mail_storage::commit_coalescer_worker_liveness()
                        .is_some_and(|workers| workers.expected > 0)
                );
                let running: serde_json::Value =
                    serde_json::from_str(&health_check(&ctx).unwrap()).unwrap();
                assert_eq!(running["queues"]["wbq"]["capacity"], 257);
                assert_eq!(
                    running["queues"]["commit_coalescer"]["soft_cap"],
                    configured_soft_cap
                );
                mcp_agent_mail_storage::wbq_shutdown();
            },
        );
    }

    #[test]
    fn health_check_does_not_initialize_missing_sqlite() {
        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        std::fs::create_dir_all(&storage_root).expect("create storage root");
        let db_path = temp.path().join("missing-health-check.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
            ],
            || {
                Config::reset_cached();
                let ctx = McpContext::new(Cx::for_testing(), 1);
                let response = health_check(&ctx).expect("health_check should serialize");
                let value: serde_json::Value =
                    serde_json::from_str(&response).expect("parse health_check json");
                assert_eq!(value["status"], "error");
                assert_eq!(value["semantic_readiness"]["status"], "fail");
                assert!(
                    value["semantic_readiness"]["detail"]
                        .as_str()
                        .is_some_and(|detail| detail.contains("refuses to initialize")),
                    "missing sqlite detail should explain non-mutating refusal: {value}"
                );
            },
        );

        assert!(
            !db_path.exists(),
            "health_check must not create a missing sqlite file"
        );
    }

    #[test]
    fn hot_health_check_does_not_advance_writer_epoch_or_touch_sqlite_family() {
        let _guard = HEALTH_CHECK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        std::fs::create_dir_all(&storage_root).expect("storage root");
        let db_path = temp.path().join("hot-health.sqlite3");
        let database_url = format!("sqlite:///{}", db_path.display());
        let storage_root_value = storage_root.display().to_string();

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", database_url.as_str()),
                ("STORAGE_ROOT", storage_root_value.as_str()),
            ],
            || {
                Config::reset_cached();
                let cx = Cx::for_testing();
                let runtime = RuntimeBuilder::current_thread()
                    .build()
                    .expect("test runtime");
                let pool = get_db_pool().expect("bootstrap live pool");
                let conn = match runtime.block_on(pool.acquire(&cx)) {
                    Outcome::Ok(conn) => conn,
                    Outcome::Err(error) => panic!("bootstrap acquire failed: {error}"),
                    Outcome::Cancelled(_) => panic!("bootstrap acquire was cancelled"),
                    Outcome::Panicked(_) => panic!("bootstrap acquire panicked"),
                };
                drop(conn);
                drop(pool);

                let family = || {
                    std::iter::once(db_path.clone())
                        .chain(["-journal", "-wal", "-shm"].into_iter().map(|suffix| {
                            let mut path = db_path.as_os_str().to_os_string();
                            path.push(suffix);
                            PathBuf::from(path)
                        }))
                        .map(|path| (path.clone(), std::fs::read(path).ok()))
                        .collect::<Vec<_>>()
                };
                let before_family = family();
                let before_epoch = crate::archive_read::writer_epoch_for_test();
                let ctx = McpContext::new(cx, 1);
                let response = health_check(&ctx).expect("hot health check");
                let value: serde_json::Value =
                    serde_json::from_str(&response).expect("health response json");
                assert_eq!(value["verdicts"]["db_health"]["status"], "green", "{value}");
                assert_eq!(
                    crate::archive_read::writer_epoch_for_test(),
                    before_epoch,
                    "hot health reads must not enter the durable-writer epoch"
                );
                // FrankenSQLite's process-global namespace retains a writer fd
                // for the mailbox after the bootstrap pool drops; re-opening
                // the path (even with SQLITE_OPEN_READ_ONLY) can drive
                // WAL-checkpoint housekeeping through that fd, which rewrites
                // only the main-db header change-counter fields (bytes 24..28
                // and 92..96). That is engine-level durability housekeeping,
                // not mailbox data mutation (br-mmnyj tracks the engine-side
                // zero-footprint gap). Everything else must stay byte-for-byte
                // unchanged: same family members, same sizes, identical data
                // pages and sidecars.
                let after_family = family();
                let mask_change_counter = |bytes: &[u8]| {
                    let mut masked = bytes.to_vec();
                    for range in [24..28usize, 92..96usize] {
                        if masked.len() >= range.end {
                            masked[range].fill(0);
                        }
                    }
                    masked
                };
                assert_eq!(after_family.len(), before_family.len());
                for (index, ((before_path, before_bytes), (after_path, after_bytes))) in
                    before_family.iter().zip(after_family.iter()).enumerate()
                {
                    assert_eq!(
                        before_path, after_path,
                        "family member order must be stable"
                    );
                    if index == 0 {
                        let before = before_bytes
                            .as_deref()
                            .expect("bootstrap must have created the mailbox db");
                        let after = after_bytes
                            .as_deref()
                            .expect("hot health read must not remove the mailbox db");
                        assert_eq!(
                            before.len(),
                            after.len(),
                            "hot health reads must not change the mailbox db size"
                        );
                        let first_diff = mask_change_counter(before)
                            .iter()
                            .zip(mask_change_counter(after).iter())
                            .position(|(lhs, rhs)| lhs != rhs);
                        assert_eq!(
                            first_diff, None,
                            "hot health reads must leave the mailbox db byte-for-byte \
                             unchanged outside the header change-counter fields \
                             (first divergent byte offset shown above)"
                        );
                    } else {
                        assert_eq!(
                            before_bytes,
                            after_bytes,
                            "hot health reads must leave sidecar {} byte-for-byte unchanged",
                            before_path.display()
                        );
                    }
                }
            },
        );
    }

    #[test]
    fn health_check_direct_sqlite_probe_uses_mailbox_runtime_engine() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("health-check-engine.sqlite3");
        // The probe opens an existing mailbox read-only and never creates one.
        let seed = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("seed db");
        seed.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        drop(seed);

        let conn = open_health_check_sync_db_connection(&db_path)
            .expect("health_check direct probe should open sqlite");
        let type_name = std::any::type_name_of_val(&conn);

        assert!(
            type_name.contains("sqlmodel_frankensqlite"),
            "health_check must use the normal SQLModel FrankenSQLite runtime, got {type_name}"
        );
        assert!(
            type_name.contains("FrankenConnection"),
            "health_check must use the FrankenSQLite connection type on the normal path: {type_name}"
        );
    }

    #[test]
    fn health_check_archive_inventory_is_amortized_o1_via_epoch_cache() {
        let _guard = crate::tool_util::READ_POOL_TEST_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::tool_util::reset_read_archive_inventory_cache();

        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("health-cache.sqlite3");
        let repo = git2::Repository::init(&storage_root).expect("init archive repo");

        let project_dir = storage_root.join("projects").join("cache-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        let message_dir = project_dir.join("messages").join("2026").join("07");
        std::fs::create_dir_all(&agent_dir).expect("create agent dir");
        std::fs::create_dir_all(&message_dir).expect("create message dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"cache-project","human_key":"/cache-project"}"#,
        )
        .expect("write project metadata");
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"name":"Alice","program":"coder","model":"test","inception_ts":"2026-07-01T12:00:00Z","last_active_ts":"2026-07-01T12:00:00Z"}"#,
        )
        .expect("write agent profile");
        std::fs::write(
            message_dir.join("2026-07-01T12-00-00Z__first__1.md"),
            "---json\n{\"id\":1,\"from\":\"Alice\",\"to\":[],\"subject\":\"First\"}\n---\nbody\n",
        )
        .expect("write first message");

        {
            let mut index = repo.index().expect("open git index");
            index
                .add_all(["projects"], git2::IndexAddOption::DEFAULT, None)
                .expect("stage archive tree");
            index.write().expect("write git index");
            let tree_id = index.write_tree().expect("write git tree");
            let tree = repo.find_tree(tree_id).expect("load git tree");
            let sig = git2::Signature::now("test", "test@example.com").expect("git signature");
            repo.commit(Some("HEAD"), &sig, &sig, "seed archive", &tree, &[])
                .expect("commit archive tree");
        }
        std::fs::write(
            storage_root
                .join(".git")
                .join(mcp_agent_mail_storage::ARCHIVE_EPOCH_FILE_NAME),
            format!("1{}", "aa".repeat(16)),
        )
        .expect("write epoch token");

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        conn.query_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'cache-project', '/cache-project', 0)",
            &[],
        )
        .expect("insert project");
        conn.query_sync(
            "INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts, attachments_policy, contact_policy) \
             VALUES (1, 1, 'Alice', 'coder', 'test', '', 0, 0, 'auto', 'auto')",
            &[],
        )
        .expect("insert agent");
        conn.query_sync(
            "INSERT INTO messages (id, project_id, sender_id, subject, body_md, importance, ack_required, created_ts, attachments) \
             VALUES (1, 1, 1, 'First', 'body', 'normal', 0, 0, '[]')",
            &[],
        )
        .expect("insert message");
        drop(conn);

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
            ],
            || {
                Config::reset_cached();
                crate::tool_util::reset_read_archive_inventory_cache();
                let cx = Cx::for_testing();
                let ctx = McpContext::new(cx, 1);
                for call_idx in 0..5 {
                    let raw = health_check(&ctx).expect("health_check ok");
                    let value: serde_json::Value =
                        serde_json::from_str(&raw).expect("parse health_check json");
                    assert_eq!(value["status"], "ok", "call {call_idx}: {value}");
                    assert_eq!(
                        value["semantic_readiness"]["status"], "ok",
                        "call {call_idx}: {value}"
                    );
                }
                assert_eq!(
                    crate::tool_util::read_archive_inventory_scan_count(),
                    1,
                    "repeated health_check calls on an unchanged epoch-stamped archive must scan only once (O(1) amortized)"
                );

                // Simulate a new archive message landing with an epoch token advance while SQLite lags.
                std::fs::write(
                    message_dir.join("2026-07-01T12-01-00Z__second__2.md"),
                    "---json\n{\"id\":2,\"from\":\"Alice\",\"to\":[],\"subject\":\"Second\"}\n---\nbody\n",
                )
                .expect("write second message");
                std::fs::write(
                    storage_root
                        .join(".git")
                        .join(mcp_agent_mail_storage::ARCHIVE_EPOCH_FILE_NAME),
                    format!("1{}", "bb".repeat(16)),
                )
                .expect("advance epoch token");

                let raw = health_check(&ctx).expect("health_check after drift");
                let value: serde_json::Value =
                    serde_json::from_str(&raw).expect("parse health_check json");
                assert_eq!(
                    crate::tool_util::read_archive_inventory_scan_count(),
                    2,
                    "epoch token advance must invalidate cached archive inventory on next health_check"
                );
                assert_eq!(
                    value["status"], "error",
                    "health_check must report error when archive advances ahead of SQLite: {value}"
                );
            },
        );
        crate::tool_util::reset_read_archive_inventory_cache();
    }

    #[test]
    fn list_agents_uses_live_read_lane_when_archive_is_ahead() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("stale-list-agents.sqlite3");
        let project_dir = storage_root.join("projects").join("archive-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        std::fs::create_dir_all(&agent_dir).expect("create agent dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"archive-project","human_key":"/archive-project"}"#,
        )
        .expect("write project metadata");
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"name":"Alice","program":"coder","model":"test","inception_ts":"2026-04-01T12:00:00Z","last_active_ts":"2026-04-01T12:00:00Z"}"#,
        )
        .expect("write agent profile");

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        drop(conn);

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::for_testing();
                    let ctx = McpContext::new(cx.clone(), 1);
                    assert!(
                        list_agents(&ctx, "/archive-project".to_string(), None, None)
                            .await
                            .is_err(),
                        "an archive-only project must not be reconstructed by a read request"
                    );
                });
            },
        );
    }

    #[test]
    fn redact_database_url_memory_db() {
        // In-memory SQLite should pass through unchanged
        assert_eq!(
            redact_database_url("sqlite:///:memory:"),
            "sqlite:///:memory:"
        );
    }

    #[test]
    fn redact_database_url_multiple_at_signs() {
        // Edge case: multiple @ signs — last one is the host separator
        let result = redact_database_url("postgres://user:p@ss@host/db");
        assert_eq!(result, "postgres://****@host/db");
    }

    /// GH#310 follow-up: a caller socket only describes the server an
    /// EXPLICIT pane id belongs to. When the pane falls back to this
    /// process's own `$TMUX_PANE`, the socket must be ignored rather than
    /// used to query the caller's server about the daemon's own pane.
    #[test]
    fn pane_request_target_ignores_the_caller_socket_without_an_explicit_pane() {
        use mcp_agent_mail_core::TmuxServer;

        // No caller pane env: the fallback fails closed without running tmux.
        with_process_env_overrides_for_test(&[("TMUX_PANE", "")], || {
            let caller_socket = Some("/tmp/tmux-1000/caller");
            let (pane, server) = pane_request_target(None, caller_socket);
            assert!(pane.is_empty(), "no pane and no $TMUX_PANE fails closed");
            assert_eq!(server, TmuxServer::AMBIENT);

            let (pane, server) = pane_request_target(Some("   "), caller_socket);
            assert!(pane.is_empty(), "blank pane_id is the same as absent");
            assert_eq!(server, TmuxServer::AMBIENT);

            let (pane, server) = pane_request_target(Some(" %7 "), caller_socket);
            assert_eq!(pane, "%7");
            assert_eq!(server, TmuxServer::at_socket("/tmp/tmux-1000/caller"));

            let (pane, server) = pane_request_target(Some("%7"), None);
            assert_eq!(pane, "%7");
            assert_eq!(server, TmuxServer::AMBIENT);
        });
    }

    #[test]
    fn resolve_identity_from_project_keys_falls_back_to_human_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        let xdg_config_home = temp.path().join("xdg-config");
        let xdg_config_home_text = xdg_config_home.to_string_lossy().into_owned();
        let home = temp.path().join("home");
        let home_text = home.to_string_lossy().into_owned();

        with_process_env_overrides_for_test(
            &[
                ("XDG_CONFIG_HOME", xdg_config_home_text.as_str()),
                ("HOME", home_text.as_str()),
            ],
            || {
                let raw_project_key = "test-project".to_string();
                let human_key = temp
                    .path()
                    .join("pane-identity-human-key")
                    .to_string_lossy()
                    .into_owned();
                let pane = "%17";
                let written_path =
                    mcp_agent_mail_core::write_identity(&human_key, pane, "BlueLake")
                        .expect("write");

                assert!(
                    written_path.starts_with(&xdg_config_home),
                    "identity test wrote outside temp config home: {written_path:?}"
                );

                let resolved = resolve_identity_from_project_keys(
                    &[raw_project_key, human_key],
                    pane,
                    mcp_agent_mail_core::TmuxServer::AMBIENT,
                )
                .expect("resolve identity across project keys");
                assert_eq!(resolved.0, "BlueLake");
                assert_eq!(resolved.1, written_path);
            },
        );
    }
}
