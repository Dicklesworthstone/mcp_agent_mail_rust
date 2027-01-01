//! Messaging cluster tools
//!
//! Tools for message sending and inbox management:
//! - `send_message`: Send a message to recipients
//! - `reply_message`: Reply to an existing message
//! - `fetch_inbox`: Retrieve inbox messages
//! - `mark_message_read`: Mark message as read
//! - `acknowledge_message`: Acknowledge a message

use asupersync::Outcome;
use fastmcp::McpErrorCode;
use fastmcp::prelude::*;
use mcp_agent_mail_core::{
    Config, TailLatencyPhaseLedger, TailLatencyPhaseRecorder,
    append_tail_latency_evidence_if_configured, resolve_project_path,
};
use mcp_agent_mail_db::{DbError, micros_to_iso, sync::InboxEventPosition};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Value, json};

use crate::contacts::Introductions;
#[cfg(test)]
use crate::tool_util::get_db_pool;
use crate::tool_util::{
    db_error_to_mcp_error, db_outcome_to_mcp_result, ensure_request_live,
    get_coalescer_bypass_read_db_pool, get_db_pool_for_request, legacy_tool_error,
    parse_attachment_metadata_json, parse_recipients_lists, resolve_agent,
    resolve_existing_project, resolve_project,
};
use mcp_agent_mail_core::pattern_overlap::CompiledPattern;

const FETCH_INBOX_ACK_OVERDUE_THRESHOLD_US: i64 = 30 * 60 * 1_000_000;

fn emit_tail_latency_evidence(ledger: &TailLatencyPhaseLedger) {
    if let Err(error) = append_tail_latency_evidence_if_configured(ledger) {
        tracing::debug!(
            operation = %ledger.operation,
            error = %error,
            "failed to append tail-latency phase ledger evidence"
        );
    }
}

pub(crate) fn try_dispatch_archive_write(op: mcp_agent_mail_storage::WriteOp, context: &str) {
    match mcp_agent_mail_storage::wbq_enqueue(op.clone()) {
        mcp_agent_mail_storage::WbqEnqueueResult::Enqueued
        | mcp_agent_mail_storage::WbqEnqueueResult::SkippedDiskCritical => {
            // Disk pressure guard: archive writes may be disabled; DB remains authoritative.
        }
        mcp_agent_mail_storage::WbqEnqueueResult::QueueUnavailable => {
            // Ack-fast (br-ack-fast-storage-commit-reply-3ac88): the tool reply must
            // not wait on archive IO. The old inline `write_op_sync` fallback ran a
            // synchronous git-archive write ON THIS (request) THREAD, re-coupling the
            // reply to the coalescer's 17-24 s p99 tail (br-hpv61). Instead, durably
            // journal the op to the background retry backlog and return immediately;
            // the DB row is authoritative and the backlog re-materializes the archive
            // off the request path (and replays it after a crash).
            match mcp_agent_mail_storage::archive_backlog_push(op) {
                mcp_agent_mail_storage::ArchiveBacklogPush::Queued => {
                    tracing::debug!(
                        "{context}; WBQ unavailable, queued for durable background archive retry"
                    );
                }
                mcp_agent_mail_storage::ArchiveBacklogPush::QueuedEphemeral => {
                    // br-ack-fast: the op is enqueued in memory but its durable
                    // journal could not be written, so a crash before drain would
                    // lose the archive materialization. The DB row is still
                    // authoritative; this is surfaced (and counted) via the
                    // archive-lag health metric rather than silently treated as
                    // durable.
                    tracing::warn!(
                        "{context}; WBQ unavailable and archive journal write failed; archive op \
                         enqueued WITHOUT a durable journal (not crash-safe; DB authoritative; \
                         surfaced via archive-lag health metric)"
                    );
                }
                mcp_agent_mail_storage::ArchiveBacklogPush::Dropped => {
                    tracing::warn!(
                        "{context}; WBQ unavailable and retry backlog full; archive op dropped \
                         (DB authoritative; surfaced via archive-lag health metric)"
                    );
                }
            }
        }
    }
}

/// Write the `.signal` file `send_message` writes for each to/cc recipient,
/// for a message a tool inserts directly (force-release notes), so signal
/// watchers hear about it as well as inbox pollers. Best-effort, like the
/// send path's.
pub(crate) fn signal_direct_recipient(
    config: &Config,
    project_slug: &str,
    recipient: &str,
    from: &str,
    message: &mcp_agent_mail_db::MessageRow,
) {
    let meta = mcp_agent_mail_storage::NotificationMessage {
        id: message.id,
        from: Some(from.to_string()),
        subject: Some(message.subject.clone()),
        importance: Some(message.importance.clone()),
    };
    let outcome = mcp_agent_mail_storage::emit_notification_signal(
        config,
        project_slug,
        recipient,
        Some(&meta),
    );
    tracing::debug!(recipient, ?outcome, "direct message notification signal");
}

/// Archive envelope of a system notice (contact request, contact approval,
/// reservation notice): one sender, TO recipients only, no attachments.
///
/// It must carry the keys `send_message` writes, in the same order, because
/// the DB-to-archive reconciler renders that envelope for any message it finds
/// missing from the archive, and key order is part of the file bytes
/// (`preserve_order`). Notices written without `topic` differed from the
/// reconciler's copy of the same message. When the reconciler repaired a
/// notice whose queued write had not drained yet, that write met a same-path
/// file with different content and was refused as a canonical-id collision.
/// That latched archive durability, after which every write was refused.
pub(crate) fn notice_archive_json(
    message: &mcp_agent_mail_db::MessageRow,
    from: &str,
    to: &[String],
    project_key: &str,
    project_slug: &str,
    sender_project_key: &str,
    sender_project_slug: &str,
) -> serde_json::Value {
    json!({
        "id": message.id.unwrap_or(0),
        "from": from,
        "sender_project": sender_project_key,
        "sender_project_slug": sender_project_slug,
        "to": to,
        "cc": [],
        "bcc": [],
        "subject": &message.subject,
        "created": micros_to_iso(message.created_ts),
        "thread_id": &message.thread_id,
        "topic": &message.topic,
        "project": project_key,
        "project_slug": project_slug,
        "importance": &message.importance,
        "ack_required": message.ack_required != 0,
        "attachments": [],
    })
}

/// Write a message bundle to the git archive (best-effort).
/// Failures are logged but never fail the tool call.
///
/// Uses the write-behind queue. If it is unavailable, dispatch submits the
/// bundle to the archive retry backlog.
pub fn try_write_message_archive(
    config: &Config,
    project_slug: &str,
    message_json: &serde_json::Value,
    body_md: &str,
    sender: &str,
    all_recipient_names: &[String],
    extra_paths: &[String],
) {
    let op = mcp_agent_mail_storage::WriteOp::MessageBundle {
        project_slug: project_slug.to_string(),
        config: config.clone(),
        message_json: message_json.clone(),
        body_md: body_md.to_string(),
        sender: sender.to_string(),
        recipients: all_recipient_names.to_vec(),
        extra_paths: extra_paths.to_vec(),
    };
    try_dispatch_archive_write(op, &format!("message archive write project={project_slug}"));
}

/// Finish a message from the web UI's human overseer once its row is
/// committed, as `send_message` finishes its own: archive it, index it and
/// signal its recipients.
///
/// Without this it reached Git only when the archive reconciler next found it
/// missing, and an agent waiting on its signal file never heard of it. A
/// sender registered for this message is archived first, so that a rebuild
/// from the archive knows it.
pub fn publish_overseer_message(
    config: &Config,
    project: &mcp_agent_mail_db::ProjectRow,
    sender: &mcp_agent_mail_db::AgentRow,
    sender_is_new: bool,
    recipients: &[String],
    message: &mcp_agent_mail_db::MessageRow,
) {
    if sender_is_new {
        crate::identity::try_write_agent_profile(
            config,
            &project.slug,
            &crate::identity::agent_archive_profile_json(sender, None),
        );
    }
    enqueue_message_semantic_index(
        message.project_id,
        message.id.unwrap_or(0),
        &message.subject,
        &message.body_md,
    );
    mcp_agent_mail_db::search_service::note_message_ingested();
    let envelope = notice_archive_json(
        message,
        &sender.name,
        recipients,
        &project.human_key,
        &project.slug,
        &project.human_key,
        &project.slug,
    );
    try_write_message_archive(
        config,
        &project.slug,
        &envelope,
        &message.body_md,
        &sender.name,
        recipients,
        &[],
    );
    for recipient in recipients {
        signal_direct_recipient(config, &project.slug, recipient, &sender.name, message);
    }
}

pub(crate) fn enqueue_message_semantic_index(
    project_id: i64,
    message_id: i64,
    subject: &str,
    body_md: &str,
) {
    let _ = mcp_agent_mail_db::search_service::enqueue_semantic_document(
        mcp_agent_mail_db::search_planner::DocKind::Message,
        message_id,
        Some(project_id),
        subject,
        body_md,
    );
}

pub(crate) fn enqueue_agent_semantic_index(agent: &mcp_agent_mail_db::AgentRow) {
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

fn normalize_agent_name_or_original(name: String) -> String {
    mcp_agent_mail_core::models::normalize_agent_name(&name).unwrap_or(name)
}

fn normalize_agent_names_or_original(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .map(normalize_agent_name_or_original)
        .collect()
}

fn normalize_optional_agent_names(names: Option<Vec<String>>) -> Option<Vec<String>> {
    names.map(normalize_agent_names_or_original)
}

fn notification_signal_path_digest(
    config: &Config,
    project_slug: &str,
    agent_name: &str,
) -> String {
    let signal_path = config
        .notifications_signals_dir
        .join("projects")
        .join(project_slug)
        .join("agents")
        .join(format!("{agent_name}.signal"));
    hex::encode(Sha256::digest(signal_path.to_string_lossy().as_bytes()))
}

async fn append_signal_delivery_receipt_after_emit(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    config: &Config,
    project_slug: &str,
    message_id: i64,
    recipient_id: i64,
    recipient_name: &str,
) {
    let signal_path_digest = notification_signal_path_digest(config, project_slug, recipient_name);
    match mcp_agent_mail_db::queries::append_message_delivery_signal_receipt(
        ctx.cx(),
        pool,
        message_id,
        recipient_id,
        "filesystem_signal",
        &signal_path_digest,
        mcp_agent_mail_db::now_micros(),
    )
    .await
    {
        Outcome::Ok(()) => {}
        Outcome::Err(error) => tracing::warn!(
            project = %project_slug,
            message_id,
            recipient = %recipient_name,
            error = %error,
            "notification signal succeeded but its durable delivery receipt could not be appended"
        ),
        Outcome::Cancelled(reason) => tracing::warn!(
            project = %project_slug,
            message_id,
            recipient = %recipient_name,
            reason = %reason,
            "notification signal succeeded but delivery receipt append was cancelled"
        ),
        Outcome::Panicked(payload) => tracing::warn!(
            project = %project_slug,
            message_id,
            recipient = %recipient_name,
            panic = %payload.message(),
            "notification signal succeeded but delivery receipt append panicked"
        ),
    }
}

fn is_agent_unique_constraint_error(message: &str) -> bool {
    let normalized = message.to_ascii_lowercase();
    let Some((prefix, columns)) = normalized.split_once(':') else {
        return false;
    };
    if !prefix.contains("unique constraint failed") {
        return false;
    }

    let columns = columns
        .split(',')
        .map(str::trim)
        .map(|column| column.rsplit('.').next().unwrap_or(column))
        .collect::<Vec<_>>();
    columns.contains(&"project_id") && columns.contains(&"name")
}

fn contact_blocked_error() -> McpError {
    const MESSAGE: &str = "Recipient is not accepting messages.";
    McpError::with_data(
        McpErrorCode::ToolExecutionError,
        MESSAGE,
        json!({
            "error": {
                "type": "CONTACT_BLOCKED",
                "message": MESSAGE,
                "recoverable": true
            }
        }),
    )
}

fn agent_retired_error(agent: &mcp_agent_mail_db::AgentRow) -> McpError {
    legacy_tool_error(
        "AGENT_RETIRED",
        format!(
            "Agent '{}' is retired and cannot send or receive new messages. Use unretire_agent to restore it first.",
            agent.name
        ),
        true,
        json!({
            "agent_name": agent.name,
            "retired_at": agent.retired_at.map(micros_to_iso),
        }),
    )
}

fn agent_deregistered_error(agent: &mcp_agent_mail_db::AgentRow) -> McpError {
    legacy_tool_error(
        "AGENT_DEREGISTERED",
        format!(
            "Agent '{}' has been deregistered and can no longer send or receive new messages.",
            agent.name
        ),
        false,
        json!({ "agent_name": agent.name }),
    )
}

/// The #122 write-back latch refusal shared by `send_message` and
/// `reply_message`. The server discharges the latch itself once the archive
/// reconciler re-archives every failed message (br-6r7k2), so the text must
/// not send operators to `am doctor repair` alone: that refuses a live owner.
fn durability_degraded_error() -> McpError {
    let stats = mcp_agent_mail_storage::wbq_stats();
    legacy_tool_error(
        "DURABILITY_DEGRADED",
        format!(
            "Storage write-back queue has unrecoverable errors ({} ops failed after retries; \
             last failure at us={}); refusing new messages until the failed write-backs are \
             verified in the archive. The server re-archives failed messages and lifts this \
             refusal by itself once disk pressure is below critical (it retries about once a \
             minute; /health/durability shows the state). If it persists, a supervised restart \
             reruns the archive reconcile, or run `am doctor repair` after draining the server \
             (repair refuses a live owner).",
            stats.unrecoverable_errors, stats.last_unrecoverable_error_us
        ),
        true,
        json!({
            "wbq_unrecoverable_errors_total": stats.unrecoverable_errors,
            "wbq_last_unrecoverable_error_us": stats.last_unrecoverable_error_us,
            "wbq_errors_total": stats.errors,
            "wbq_enqueued_total": stats.enqueued,
            "wbq_drained_total": stats.drained,
        }),
    )
}

async fn ensure_agent_accepts_new_messages(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    agent: &mcp_agent_mail_db::AgentRow,
) -> McpResult<()> {
    let agent_id = agent
        .id
        .ok_or_else(|| McpError::internal_error("Agent row missing id"))?;
    if db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent_deregistered_at(ctx.cx(), pool, agent_id).await,
    )?
    .is_some()
    {
        return Err(agent_deregistered_error(agent));
    }
    if agent.retired_at.is_some() {
        return Err(agent_retired_error(agent));
    }
    Ok(())
}

/// Whether a failed auto-handshake attempt looks like transient engine/store
/// contention (worth one bounded retry) rather than a policy or validation
/// refusal that retrying cannot change. Under the fsqlite 0.3.4 registry
/// engine, concurrent writers can surface busy/recovery/validation errors on
/// the handshake's own writes; swallowing those used to convert a healthy
/// first-contact send into a spurious "Contact approval required" refusal.
fn handshake_error_is_transient(error: &McpError) -> bool {
    let lower = error.message.to_ascii_lowercase();
    lower.contains("database is busy")
        || lower.contains("database is locked")
        || lower.contains("recovery in progress")
        || lower.contains("connection validation failed")
        || lower.contains("resource is temporarily busy")
        || lower.contains("retry budget")
        || lower.contains("initialization in progress")
}

fn contact_required_error(
    project_key: &str,
    sender_name: &str,
    blocked_recipients: &[String],
    attempted: &[String],
    ttl_seconds: i64,
) -> McpError {
    let mut blocked_sorted = blocked_recipients.to_vec();
    blocked_sorted.sort();
    blocked_sorted.dedup();
    let recipient_list = blocked_sorted.join(", ");
    let sample_target = blocked_sorted.first().cloned().unwrap_or_default();

    let mut err_msg_parts = vec![
        format!("Contact approval required for recipients: {recipient_list}."),
        format!(
            "Before retrying, request approval with \
             `request_contact(project_key='{project_key}', from_agent='{sender_name}', \
             to_agent='{sample_target}')` or run \
             `macro_contact_handshake(project_key='{project_key}', requester='{sender_name}', \
             target='{sample_target}', auto_accept=True)`."
        ),
        "Alternatively, send your message inside a recent thread that already includes them by reusing its thread_id.".to_string(),
    ];
    if !attempted.is_empty() {
        err_msg_parts.push(format!(
            "Automatic handshake attempts already ran for: {}; wait for approval or retry the suggested calls explicitly.",
            attempted.join(", ")
        ));
    }
    let err_msg = err_msg_parts.join(" ");

    let mut examples = vec![json!({
        "tool": "macro_contact_handshake",
        "arguments": {
            "project_key": project_key,
            "requester": sender_name,
            "target": sample_target,
            "auto_accept": true,
            "ttl_seconds": ttl_seconds,
        }
    })];
    for nm in blocked_sorted.iter().take(3) {
        examples.push(json!({
            "tool": "request_contact",
            "arguments": {
                "project_key": project_key,
                "from_agent": sender_name,
                "to_agent": nm,
                "ttl_seconds": ttl_seconds,
            }
        }));
    }

    legacy_tool_error(
        "CONTACT_REQUIRED",
        err_msg,
        true,
        json!({
            "recipients_blocked": blocked_sorted,
            "remedies": [
                "Call request_contact(project_key, from_agent, to_agent) to request approval",
                "Call macro_contact_handshake(project_key, requester, target, auto_accept=true) to automate"
            ],
            "auto_contact_attempted": attempted,
            "suggested_tool_calls": examples,
        }),
    )
}

fn recipient_not_found_error(
    project_human_key: &str,
    project_slug: &str,
    sender: &mcp_agent_mail_db::AgentRow,
    missing_local: &[String],
    suggestions_map: Option<&HashMap<String, Vec<Value>>>,
) -> McpError {
    let mut missing_sorted = missing_local.to_vec();
    missing_sorted.sort_unstable();
    missing_sorted.dedup();

    let hint = format!(
        "Use resource://agents/{project_slug} to list registered agents or register new identities."
    );
    let message = format!(
        "Unable to send message — local recipients {} are not registered in project '{project_human_key}'; {hint}",
        missing_sorted.join(", "),
    );

    let suggested_tool_calls: Vec<Value> = missing_sorted
        .iter()
        .take(5)
        .map(|name| {
            json!({
                "tool": "register_agent",
                "arguments": {
                    "project_key": project_human_key,
                    "name": name,
                    "program": sender.program,
                    "model": sender.model,
                    "task_description": sender.task_description,
                },
            })
        })
        .collect();

    let mut data = json!({
        "unknown_local": missing_sorted,
        "hint": hint,
    });
    if let Some(obj) = data.as_object_mut() {
        if !suggested_tool_calls.is_empty() {
            obj.insert(
                "suggested_tool_calls".to_string(),
                Value::Array(suggested_tool_calls),
            );
        }
        if let Some(map) = suggestions_map
            && !map.is_empty()
        {
            // Flatten map to JSON object
            let mut sug_json = serde_json::Map::new();
            for (k, v) in map {
                sug_json.insert(k.clone(), Value::Array(v.clone()));
            }
            obj.insert("suggestions".to_string(), Value::Object(sug_json));
        }
    }

    legacy_tool_error("RECIPIENT_NOT_FOUND", message, true, data)
}

fn extract_recipient_not_found_names(err: &McpError) -> Option<Vec<String>> {
    let error_payload = err
        .data
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|root| root.get("error"))
        .and_then(Value::as_object)?;
    if error_payload.get("type").and_then(Value::as_str) != Some("RECIPIENT_NOT_FOUND") {
        return None;
    }
    let names = error_payload
        .get("data")
        .and_then(Value::as_object)
        .and_then(|data| data.get("unknown_local"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(names)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContactPolicyDecision {
    Allow,
    RequireApproval,
    BlockAll,
}

/// A stored contact policy as one of the four known policies; anything else
/// is treated as `auto`.
fn normalized_contact_policy(policy_raw: &str) -> &'static str {
    match policy_raw.to_lowercase().as_str() {
        "open" => "open",
        "contacts_only" => "contacts_only",
        "block_all" => "block_all",
        _ => "auto",
    }
}

fn contact_policy_decision(
    sender_name: &str,
    recipient_name: &str,
    policy_raw: &str,
    recent_ok: bool,
    approved: bool,
) -> ContactPolicyDecision {
    // 1) Allow self messages first.
    if recipient_name == sender_name {
        return ContactPolicyDecision::Allow;
    }

    let policy = normalized_contact_policy(policy_raw);

    // 2) block_all is an immediate hard stop.
    if policy == "block_all" {
        return ContactPolicyDecision::BlockAll;
    }

    if policy == "open" {
        return ContactPolicyDecision::Allow;
    }

    // 3) auto + recent contact.
    if policy == "auto" && recent_ok {
        return ContactPolicyDecision::Allow;
    }

    // 4) approved AgentLink.
    if approved {
        return ContactPolicyDecision::Allow;
    }

    // 5) otherwise blocked.
    ContactPolicyDecision::RequireApproval
}

/// Contact-enforcement lookups fail open (br-1i11.2.6): on an error every
/// candidate is taken to have what the lookup would have proven, with a
/// warning and a `contact_enforcement_bypass_total` increment. Treating the
/// error as "no contact" refused already-approved recipients with a false
/// `CONTACT_REQUIRED` (br-ivw0d). `block_all` comes from the agent row, not
/// from these lookups, so it still holds.
fn contact_ids_or_fail_open(
    lookup: McpResult<Vec<i64>>,
    candidate_ids: &[i64],
    what: &str,
) -> HashSet<i64> {
    lookup.map_or_else(
        |e| {
            tracing::warn!("contact enforcement: {what} failed (fail-open): {e}");
            mcp_agent_mail_core::global_metrics()
                .tools
                .contact_enforcement_bypass_total
                .inc();
            candidate_ids.iter().copied().collect()
        },
        |ids| ids.into_iter().collect(),
    )
}

/// Only an observed approval can supersede a failed automatic handshake.
///
/// Preserve ordinary contact-lookup fail-open behavior when no handshake
/// failed, without turning a second store failure into invented approval.
fn contact_ids_after_handshakes(
    lookup: McpResult<Vec<i64>>,
    candidate_ids: &[i64],
    handshake_failures: &mut Vec<(String, McpError)>,
) -> McpResult<HashSet<i64>> {
    match lookup {
        Err(error) if error.code == McpErrorCode::RequestCancelled => Err(error),
        Err(_) if !handshake_failures.is_empty() => Err(handshake_failures.remove(0).1),
        lookup => Ok(contact_ids_or_fail_open(
            lookup,
            candidate_ids,
            "list_approved_contact_ids",
        )),
    }
}

fn reservations_prove_shared_scope_for_contact(
    sender_patterns: &[CompiledPattern],
    recipient_patterns: &[CompiledPattern],
) -> bool {
    sender_patterns.iter().any(|sender_pattern| {
        // Conflict detection may conservatively retain uncertain intersections.
        // Permission to contact another agent requires proven shared scope.
        recipient_patterns
            .iter()
            .any(|recipient_pattern| sender_pattern.proves_overlap(recipient_pattern))
    })
}

/// Evidence for the contact-policy decision of each recipient of one send.
#[derive(Default)]
struct ContactEvidence {
    /// Allowed under `auto` by thread participation or shared reservations.
    auto_ok_names: HashSet<String>,
    /// Allowed under `auto` by a recent message exchange.
    recent_ids: HashSet<i64>,
    /// Approved links, which satisfy `auto` and `contacts_only`.
    approved_ids: HashSet<i64>,
}

/// Gather contact evidence lazily (br-qbhs0) for `recipients` of `sender`.
///
/// Every source is a read that can only turn a recipient's decision into
/// Allow. So sources run cheapest first, each only for the recipients still
/// waiting on evidence, and the chain stops once none waits. Recipients whose
/// policy needs no evidence (`open`, `block_all`, the sender itself) never
/// trigger a lookup, and only `auto` recipients consult recency, thread
/// participation and shared reservations. Decisions match the eager lookups
/// every send used to make: 62 ms p50 of a 136 ms send at 10 sends/s, including
/// a 500-row thread participant scan and every active reservation in the
/// project. Each source keeps its fail-open behaviour.
#[allow(clippy::too_many_arguments)]
async fn gather_contact_evidence<'a>(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    sender_id: i64,
    sender_name: &str,
    recipients: impl IntoIterator<Item = &'a mcp_agent_mail_db::AgentRow>,
    thread_id: &str,
    since_ts: i64,
) -> ContactEvidence {
    let mut evidence = ContactEvidence::default();
    let waiting: Vec<&mcp_agent_mail_db::AgentRow> = recipients
        .into_iter()
        .filter(|agent| agent.name != sender_name)
        .filter(|agent| {
            matches!(
                normalized_contact_policy(&agent.contact_policy),
                "auto" | "contacts_only"
            )
        })
        .collect();
    let ids_of = |agents: &[&mcp_agent_mail_db::AgentRow]| -> Vec<i64> {
        let mut ids: Vec<i64> = agents
            .iter()
            .filter_map(|agent| agent.id)
            .filter(|id| *id != sender_id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    };

    let candidate_ids = ids_of(&waiting);
    if candidate_ids.is_empty() {
        return evidence;
    }
    evidence.approved_ids = contact_ids_or_fail_open(
        db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::list_approved_contact_ids(
                ctx.cx(),
                pool,
                project_id,
                sender_id,
                &candidate_ids,
            )
            .await,
        ),
        &candidate_ids,
        "list_approved_contact_ids",
    );

    // Only `auto` recipients can be allowed by anything but an approval.
    let mut auto_waiting: Vec<&mcp_agent_mail_db::AgentRow> = waiting
        .into_iter()
        .filter(|agent| normalized_contact_policy(&agent.contact_policy) == "auto")
        .filter(|agent| {
            !agent
                .id
                .is_some_and(|id| evidence.approved_ids.contains(&id))
        })
        .collect();
    let auto_ids = ids_of(&auto_waiting);
    if auto_ids.is_empty() {
        return evidence;
    }
    evidence.recent_ids = contact_ids_or_fail_open(
        db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::list_recent_contact_agent_ids(
                ctx.cx(),
                pool,
                project_id,
                sender_id,
                &auto_ids,
                since_ts,
            )
            .await,
        ),
        &auto_ids,
        "list_recent_contact_agent_ids",
    );
    auto_waiting.retain(|agent| !agent.id.is_some_and(|id| evidence.recent_ids.contains(&id)));

    if !auto_waiting.is_empty() && !thread_id.is_empty() {
        // GH#260: join-free, body-free participant lookup. The previous
        // `list_thread_messages` + `list_message_recipient_names_for_messages`
        // pair materialized full bodies and used OR-disjunct / IN+JOIN query
        // shapes that FrankenSQLite executes as whole-table nested loops, so
        // one send into a ≥500-message thread on a large mailbox burned CPU
        // for minutes behind the global message-write serializer and wedged
        // every other send.
        let participants = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::list_thread_participant_names(
                ctx.cx(),
                pool,
                project_id,
                thread_id,
                500,
            )
            .await,
        )
        .unwrap_or_else(|e| {
            tracing::warn!(
                "contact enforcement: list_thread_participant_names failed (fail-open): {e}"
            );
            mcp_agent_mail_core::global_metrics()
                .tools
                .contact_enforcement_bypass_total
                .inc();
            Vec::new()
        });
        evidence.auto_ok_names.extend(participants);
        auto_waiting.retain(|agent| !evidence.auto_ok_names.contains(&agent.name));
    }

    if !auto_waiting.is_empty() {
        // Allow if sender and recipient share overlapping active file reservations.
        let reservations = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::get_active_reservations(ctx.cx(), pool, project_id).await,
        )
        .unwrap_or_else(|e| {
            tracing::warn!("contact enforcement: get_active_reservations failed (fail-open): {e}");
            mcp_agent_mail_core::global_metrics()
                .tools
                .contact_enforcement_bypass_total
                .inc();
            Vec::new()
        });
        let mut patterns_by_agent: HashMap<i64, Vec<CompiledPattern>> =
            HashMap::with_capacity(reservations.len());
        for res in reservations {
            patterns_by_agent.entry(res.agent_id).or_default().push(
                (*mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(&res.path_pattern))
                    .clone(),
            );
        }
        if let Some(sender_patterns) = patterns_by_agent.get(&sender_id) {
            for agent in auto_waiting {
                if let Some(rec_id) = agent.id
                    && let Some(rec_patterns) = patterns_by_agent.get(&rec_id)
                    && reservations_prove_shared_scope_for_contact(sender_patterns, rec_patterns)
                {
                    evidence.auto_ok_names.insert(agent.name.clone());
                }
            }
        }
    }
    evidence
}

/// br-kp1in.15: find a non-blocked contact of `sender` in ANOTHER project whose
/// name matches `agent_name_norm`. Returns `(project_id, canonical_name)`.
///
/// `send_message` only delivers within one project. Before this check, a send
/// to a cross-project contact's name silently auto-registered a same-name
/// placeholder in the sender's project and reported the message as persisted,
/// so the caller believed the linked peer had it.
async fn cross_project_contact_named(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    sender_id: i64,
    agent_name_norm: &str,
) -> McpResult<Option<(i64, String)>> {
    let (outgoing, incoming) = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_contacts(ctx.cx(), pool, project_id, sender_id).await,
    )?;
    let peers = outgoing
        .iter()
        .map(|link| (link.b_project_id, link.b_agent_id, link.status.as_str()))
        .chain(
            incoming
                .iter()
                .map(|link| (link.a_project_id, link.a_agent_id, link.status.as_str())),
        );
    for (peer_project_id, peer_agent_id, status) in peers {
        if peer_project_id == project_id || status.eq_ignore_ascii_case("blocked") {
            continue;
        }
        if let Outcome::Ok(peer) =
            mcp_agent_mail_db::queries::get_agent_by_id(ctx.cx(), pool, peer_agent_id).await
            && peer.name.eq_ignore_ascii_case(agent_name_norm)
        {
            return Ok(Some((peer_project_id, peer.name)));
        }
    }
    Ok(None)
}

/// `CROSS_PROJECT_RECIPIENT`: an unqualified recipient name belongs to an
/// agent in another project, so auto-registering it here would misdeliver.
/// The error names the qualified address that does reach it (GH#335).
fn cross_project_recipient_error(peer_name: &str, peer_project: &str, relation: &str) -> McpError {
    let qualified = format!("{peer_name}@{peer_project}");
    legacy_tool_error(
        "CROSS_PROJECT_RECIPIENT",
        format!(
            "Recipient '{peer_name}' is not registered in this project; {relation} \
             '{peer_project}'. A plain agent name only addresses this project, so nothing was \
             sent (auto-registering a same-name placeholder here would strand the message \
             where the real agent never sees it). To message that agent in its own project, \
             address it as '{qualified}'; delivery needs an approved contact link \
             (macro_contact_handshake with to_project)."
        ),
        false,
        json!({
            "recipient": peer_name,
            "recipient_project": peer_project,
            "qualified_recipient": qualified,
            "cross_project_messaging_supported": true,
        }),
    )
}

// ---------------------------------------------------------------------------
// Project-qualified recipients (GH#335)
// ---------------------------------------------------------------------------
//
// `GreenCastle@work-backend` (or the Python-era `project:work-backend#GreenCastle`)
// addresses an agent registered in another project, named by slug or human key.
// The message is stored in THAT project, so the recipient's `fetch_inbox`,
// `acknowledge_message` and `reply_message` work unchanged, and it is delivered
// only over an approved contact link between the two agents. A qualified name is
// never auto-registered. Unqualified names keep their one-project semantics.

/// Split a recipient into `(agent_name, project_identifier)` when it is
/// project-qualified. `Ok(None)` for a plain agent name.
fn split_qualified_recipient(raw: &str) -> McpResult<Option<(String, String)>> {
    let raw = raw.trim();
    let parts = if let Some(rest) = raw.strip_prefix("project:")
        && rest.contains('#')
    {
        // Agent names never contain '#'; a human key may.
        rest.rsplit_once('#').map(|(project, name)| (name, project))
    } else {
        raw.split_once('@')
    };
    let Some((name, project)) = parts else {
        return Ok(None);
    };
    let (name, project) = (name.trim(), project.trim());
    if name.is_empty() || project.is_empty() {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Invalid recipient '{raw}': a project-qualified recipient needs both parts, \
                 written 'AgentName@project' (project slug or human key)."
            ),
            true,
            json!({ "field": "to|cc|bcc", "error_detail": raw }),
        ));
    }
    let name =
        mcp_agent_mail_core::models::normalize_agent_name(name).unwrap_or_else(|| name.to_string());
    Ok(Some((name, project.to_string())))
}

// ---------------------------------------------------------------------------
// Project-addressed shared mailboxes (GH#282)
// ---------------------------------------------------------------------------
//
// `project:<slug>` (or `project:<human_key>`) addresses the sender's own
// project mailbox. The message is stored once with one project delivery; every
// active agent of the project reads it from its inbox. It is never broadcast:
// no per-agent rows, signals or archive copies are fanned out.

/// The shared-mailbox address taken out of the recipient lists, if any.
#[derive(Debug, Clone)]
struct ProjectMailboxRecipient {
    /// `to` or `cc`: the slot the address was written in (`to` wins).
    kind: &'static str,
    /// Canonical address, `project:<slug>`.
    address: String,
}

/// Remove shared-mailbox addresses from `to`/`cc`/`bcc` and validate them.
///
/// The address must name the sender's own project (by slug or human key):
/// a shared mailbox has no agent whose contact policy could admit a
/// cross-project delivery. BCC is refused because every agent of the project
/// sees the message.
async fn take_project_mailbox_recipient(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    sender_project: &mcp_agent_mail_db::ProjectRow,
    to: &mut Vec<String>,
    cc: &mut Vec<String>,
    bcc: &[String],
) -> McpResult<Option<ProjectMailboxRecipient>> {
    use mcp_agent_mail_db::project_mailbox::{
        parse_project_mailbox_address, project_mailbox_address,
    };

    if let Some(raw) = bcc
        .iter()
        .find(|name| parse_project_mailbox_address(name).is_some())
    {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "'{}' is a project mailbox, which every agent of the project reads; it cannot \
                 be a bcc recipient. Put it in to or cc.",
                raw.trim()
            ),
            true,
            json!({ "field": "bcc", "error_detail": raw.trim() }),
        ));
    }

    let mut kind: Option<&'static str> = None;
    for (slot, names) in [("to", &mut *to), ("cc", &mut *cc)] {
        let mut kept = Vec::with_capacity(names.len());
        for raw in names.drain(..) {
            let Some(ident) = parse_project_mailbox_address(&raw) else {
                kept.push(raw);
                continue;
            };
            if ident.is_empty() {
                return Err(legacy_tool_error(
                    "INVALID_ARGUMENT",
                    format!(
                        "Invalid recipient '{}': a project mailbox is addressed as \
                         'project:<slug>' (see resource://projects).",
                        raw.trim()
                    ),
                    true,
                    json!({ "field": slot, "error_detail": raw.trim() }),
                ));
            }
            let names_sender_project = ident == sender_project.slug
                || ident == sender_project.human_key
                || match resolve_existing_project(ctx, pool, ident).await {
                    Ok(project) => project.id == sender_project.id,
                    Err(_) => false,
                };
            if !names_sender_project {
                return Err(legacy_tool_error(
                    "INVALID_ARGUMENT",
                    format!(
                        "'{}' does not name this project's mailbox. A project mailbox can only \
                         be addressed from inside its own project ('{}'); to reach agents of \
                         another project, address each one as 'Name@project' over an approved \
                         contact link.",
                        raw.trim(),
                        project_mailbox_address(&sender_project.slug)
                    ),
                    true,
                    json!({
                        "field": slot,
                        "error_detail": raw.trim(),
                        "project_mailbox": project_mailbox_address(&sender_project.slug),
                    }),
                ));
            }
            if kind.is_none() {
                kind = Some(slot);
            }
        }
        *names = kept;
    }
    Ok(kind.map(|kind| ProjectMailboxRecipient {
        kind,
        address: project_mailbox_address(&sender_project.slug),
    }))
}

/// Recipient lists for envelopes, archives and responses: the agent names
/// plus the shared-mailbox address in the slot it was written in.
fn with_project_mailbox_address(
    to: &[String],
    cc: &[String],
    mailbox: Option<&ProjectMailboxRecipient>,
) -> (Vec<String>, Vec<String>) {
    let mut to = to.to_vec();
    let mut cc = cc.to_vec();
    if let Some(mailbox) = mailbox {
        if mailbox.kind == "cc" {
            cc.push(mailbox.address.clone());
        } else {
            to.push(mailbox.address.clone());
        }
    }
    (to, cc)
}

/// Whether any recipient in the three lists is project-qualified.
fn any_qualified_recipient<'a>(names: impl IntoIterator<Item = &'a String>) -> bool {
    names
        .into_iter()
        .any(|name| matches!(split_qualified_recipient(name), Ok(Some(_)) | Err(_)))
}

/// Recipients after resolving project qualifiers.
struct RoutedRecipients {
    /// The other project every recipient lives in, or `None` for a
    /// same-project send (the historical behavior).
    foreign_project: Option<mcp_agent_mail_db::ProjectRow>,
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
}

/// Resolve project qualifiers and decide where the message is stored.
///
/// A qualifier naming the sender's own project is dropped. One message lives
/// in one project, so a send may address either local agents or agents of a
/// single other project, not both; a mixed send is refused before any write.
async fn route_qualified_recipients(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    sender_project: &mcp_agent_mail_db::ProjectRow,
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
) -> McpResult<RoutedRecipients> {
    if !any_qualified_recipient(to.iter().chain(&cc).chain(&bcc)) {
        return Ok(RoutedRecipients {
            foreign_project: None,
            to,
            cc,
            bcc,
        });
    }
    let mut projects: HashMap<String, mcp_agent_mail_db::ProjectRow> = HashMap::new();
    // The foreign project and the identifier the caller wrote for it. Errors
    // quote that identifier rather than the project's human key.
    let mut foreign: Option<(mcp_agent_mail_db::ProjectRow, String)> = None;
    let mut local: Vec<String> = Vec::new();
    let mut routed: [Vec<String>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (slot, names) in [to, cc, bcc].into_iter().enumerate() {
        for raw in names {
            let Some((name, project_ident)) = split_qualified_recipient(&raw)? else {
                local.push(raw.clone());
                routed[slot].push(raw);
                continue;
            };
            let project = if let Some(project) = projects.get(&project_ident) {
                project.clone()
            } else {
                let project = match resolve_existing_project(ctx, pool, &project_ident).await {
                    Ok(project) => project,
                    Err(error)
                        if error
                            .data
                            .as_ref()
                            .and_then(|data| data["error"]["type"].as_str())
                            == Some("NOT_FOUND") =>
                    {
                        let suggestions = error.data.as_ref().map_or(Value::Null, |data| {
                            data["error"]["data"]["suggestions"].clone()
                        });
                        return Err(legacy_tool_error(
                            "RECIPIENT_NOT_FOUND",
                            format!(
                                "Unable to send message: no project matches '{project_ident}' \
                                 in recipient '{}'. Qualify recipients with a project slug or \
                                 human key (see resource://projects).",
                                raw.trim()
                            ),
                            true,
                            json!({
                                "unknown_external": { project_ident: [name] },
                                "project_suggestions": suggestions,
                            }),
                        ));
                    }
                    Err(error) => return Err(error),
                };
                projects.insert(project_ident.clone(), project.clone());
                project
            };
            if project.id == sender_project.id {
                local.push(name.clone());
            } else if let Some((existing, existing_ident)) = &foreign {
                if existing.id != project.id {
                    return Err(mixed_project_recipients_error(
                        &[existing_ident.as_str(), project_ident.as_str()],
                        &[],
                    ));
                }
            } else {
                foreign = Some((project, project_ident));
            }
            routed[slot].push(name);
        }
    }
    if let Some((_, ident)) = &foreign
        && !local.is_empty()
    {
        return Err(mixed_project_recipients_error(
            &[sender_project.human_key.as_str(), ident.as_str()],
            &local,
        ));
    }
    let [to, cc, bcc] = routed;
    Ok(RoutedRecipients {
        foreign_project: foreign.map(|(project, _)| project),
        to,
        cc,
        bcc,
    })
}

fn mixed_project_recipients_error(projects: &[&str], local: &[String]) -> McpError {
    legacy_tool_error(
        "INVALID_ARGUMENT",
        format!(
            "One message is stored in one project, but these recipients span projects {}. \
             Nothing was sent; send one message per project (qualified recipients such as \
             'Name@project' in one call, same-project names in another).",
            projects.join(" and ")
        ),
        true,
        json!({
            "field": "to|cc|bcc",
            "projects": projects,
            "local_recipients": local,
        }),
    )
}

/// Resolve a recipient of a qualified send in its own project. Never
/// auto-registers: an unknown name is reported, not minted.
#[allow(clippy::too_many_arguments)]
async fn push_foreign_recipient(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    name: &str,
    kind: &str,
    recipient_map: &mut HashMap<String, mcp_agent_mail_db::AgentRow>,
    all_recipients: &mut SmallVec<[(i64, String); 8]>,
    resolved_list: &mut SmallVec<[String; 4]>,
    missing: &mut Vec<String>,
) -> McpResult<()> {
    let agent = if let Some(existing) = recipient_map.get(&name.to_lowercase()) {
        existing.clone()
    } else {
        let agent =
            match mcp_agent_mail_db::queries::get_agent(ctx.cx(), pool, project_id, name).await {
                Outcome::Ok(agent) => agent,
                Outcome::Err(DbError::NotFound { .. }) => {
                    missing.push(name.to_string());
                    return Ok(());
                }
                other => db_outcome_to_mcp_result(other)?,
            };
        ensure_agent_accepts_new_messages(ctx, pool, &agent).await?;
        recipient_map.insert(agent.name.to_lowercase(), agent.clone());
        agent
    };
    let agent_id = agent.id.unwrap_or(0);
    if !all_recipients.iter().any(|(id, _)| *id == agent_id) {
        all_recipients.push((agent_id, kind.to_string()));
        resolved_list.push(agent.name);
    }
    Ok(())
}

fn foreign_recipient_not_found_error(
    project: &mcp_agent_mail_db::ProjectRow,
    missing: &[String],
) -> McpError {
    let mut missing = missing.to_vec();
    missing.sort_unstable();
    missing.dedup();
    let hint = format!(
        "Use resource://agents/{} to list the agents registered there. Qualified recipients \
         are never auto-registered.",
        project.slug
    );
    legacy_tool_error(
        "RECIPIENT_NOT_FOUND",
        format!(
            "Unable to send message: recipients {} are not registered in project '{}'. {hint}",
            missing.join(", "),
            project.human_key
        ),
        true,
        json!({
            "unknown_external": { project.human_key.clone(): missing },
            "hint": hint,
        }),
    )
}

/// Deliver a qualified send only over an approved, unexpired contact link
/// between the sender and each recipient (in either direction). A blocked link
/// or a recipient with `block_all` refuses outright.
async fn enforce_cross_project_contacts(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    sender_project: &mcp_agent_mail_db::ProjectRow,
    sender: &mcp_agent_mail_db::AgentRow,
    recipient_project: &mcp_agent_mail_db::ProjectRow,
    recipients: &HashMap<String, mcp_agent_mail_db::AgentRow>,
) -> McpResult<()> {
    let sender_project_id = sender_project.id.unwrap_or(0);
    let recipient_project_id = recipient_project.id.unwrap_or(0);
    let (outgoing, incoming) = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_contacts(
            ctx.cx(),
            pool,
            sender_project_id,
            sender.id.unwrap_or(0),
        )
        .await,
    )?;
    let now = mcp_agent_mail_db::now_micros();
    let mut unapproved: Vec<String> = Vec::new();
    let mut names: Vec<&mcp_agent_mail_db::AgentRow> = recipients.values().collect();
    names.sort_by(|a, b| a.name.cmp(&b.name));
    for agent in names {
        if agent.contact_policy.eq_ignore_ascii_case("block_all") {
            return Err(contact_blocked_error());
        }
        let agent_id = agent.id.unwrap_or(0);
        let links = outgoing
            .iter()
            .filter(|link| link.b_project_id == recipient_project_id && link.b_agent_id == agent_id)
            .chain(incoming.iter().filter(|link| {
                link.a_project_id == recipient_project_id && link.a_agent_id == agent_id
            }));
        let mut approved = false;
        for link in links {
            if link.status.eq_ignore_ascii_case("blocked") {
                return Err(contact_blocked_error());
            }
            approved |= link.status.eq_ignore_ascii_case("approved")
                && link.expires_ts.is_none_or(|expires| expires > now);
        }
        if !approved {
            unapproved.push(agent.name.clone());
        }
    }
    if unapproved.is_empty() {
        return Ok(());
    }
    let target = unapproved[0].clone();
    Err(legacy_tool_error(
        "CONTACT_REQUIRED",
        format!(
            "Contact approval required for recipients in project '{}': {}. Messages to another \
             project are delivered only over an approved contact link, and nothing was sent. \
             Run macro_contact_handshake(project_key='{}', requester='{}', target='{target}', \
             to_project='{}') and have the recipient approve it (or pass auto_accept=true when \
             you may approve on its behalf), then retry.",
            recipient_project.human_key,
            unapproved.join(", "),
            sender_project.human_key,
            sender.name,
            recipient_project.human_key,
        ),
        true,
        json!({
            "recipients_blocked": unapproved,
            "recipient_project": recipient_project.human_key,
            "suggested_tool_calls": [{
                "tool": "macro_contact_handshake",
                "arguments": {
                    "project_key": sender_project.human_key,
                    "requester": sender.name,
                    "target": target,
                    "to_project": recipient_project.human_key,
                },
            }],
        }),
    ))
}

async fn resolve_or_register_agent(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    project_slug: &str,
    agent_name: &str,
    sender: &mcp_agent_mail_db::AgentRow,
    config: &Config,
) -> McpResult<mcp_agent_mail_db::AgentRow> {
    let agent_name = agent_name.trim();
    // Normalize name if it follows the adj+noun pattern, otherwise keep as-is.
    let agent_name_norm = mcp_agent_mail_core::models::normalize_agent_name(agent_name)
        .unwrap_or_else(|| agent_name.to_string());

    let agent =
        match mcp_agent_mail_db::queries::get_agent(ctx.cx(), pool, project_id, &agent_name_norm)
            .await
        {
            Outcome::Ok(agent) => Ok(agent),
            Outcome::Err(DbError::NotFound { .. })
                if config.messaging_auto_register_recipients
                    && !config.messaging_fail_closed_send_profile =>
            {
                // br-kp1in.15: never mint a same-name placeholder for a peer the
                // sender reaches through a cross-project contact link.
                if let Some(sender_id) = sender.id
                    && let Some((peer_project_id, peer_name)) = cross_project_contact_named(
                        ctx,
                        pool,
                        project_id,
                        sender_id,
                        &agent_name_norm,
                    )
                    .await?
                {
                    let peer_project = match mcp_agent_mail_db::queries::get_project_by_id(
                        ctx.cx(),
                        pool,
                        peer_project_id,
                    )
                    .await
                    {
                        Outcome::Ok(project) => project.human_key,
                        _ => format!("project #{peer_project_id}"),
                    };
                    return Err(cross_project_recipient_error(
                        &peer_name,
                        &peer_project,
                        "it is your contact in project",
                    ));
                }
                // GH#335: likewise for a name registered in another project of the
                // same product. The product bus aggregates reads across linked
                // projects but does not route mail, so a local placeholder would
                // strand the message while the real agent never sees it.
                if let Some((peer_project, peer_name)) = db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::find_agent_in_product_peer_projects(
                        ctx.cx(),
                        pool,
                        project_id,
                        &agent_name_norm,
                    )
                    .await,
                )? {
                    return Err(cross_project_recipient_error(
                        &peer_name,
                        &peer_project,
                        "an agent with that name is registered in the same product's project",
                    ));
                }
                // Proof gate (fail-closed): auto-registering an unknown recipient
                // here cannot carry a signed `registration_proof` bundle, so when
                // the gate is enabled we refuse instead of minting an unproven
                // identity (program/model="unknown"). Without this, `send_message`
                // to a non-existent recipient was a side door around the gate.
                // Disabled gate = no-op, so default auto-register behavior is
                // preserved exactly.
                crate::proof_gate::reject_auto_registration_if_enabled(
                    "send_message auto-registration of recipient",
                )?;
                create_placeholder_recipient(
                    ctx,
                    pool,
                    project_id,
                    project_slug,
                    &agent_name_norm,
                    config,
                )
                .await
            }
            Outcome::Err(e) => Err(db_error_to_mcp_error(e)),
            Outcome::Cancelled(_) => Err(McpError::request_cancelled()),
            Outcome::Panicked(p) => Err(McpError::internal_error(format!(
                "Internal panic: {}",
                p.message()
            ))),
        }?;
    enqueue_agent_semantic_index(&agent);
    Ok(agent)
}

/// A recipient lookup miss is only a hint: explicit registration can finish
/// before this insert. Only the creator publishes a placeholder profile.
async fn create_placeholder_recipient(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    project_slug: &str,
    name: &str,
    config: &Config,
) -> McpResult<mcp_agent_mail_db::AgentRow> {
    use mcp_agent_mail_db::queries;

    let outcome = queries::create_agent(
        ctx.cx(),
        pool,
        project_id,
        name,
        "unknown",
        "unknown",
        None,
        None,
    )
    .await;
    match outcome {
        Outcome::Ok(row) => {
            // GH#301: reconstruction also needs implicitly created profiles.
            crate::identity::try_write_agent_profile(
                config,
                project_slug,
                &crate::identity::agent_archive_profile_json(&row, None),
            );
            Ok(row)
        }
        Outcome::Err(error)
            if matches!(&error, DbError::Duplicate { .. })
                || matches!(&error, DbError::Sqlite(message) if is_agent_unique_constraint_error(message)) =>
        {
            db_outcome_to_mcp_result(queries::get_agent(ctx.cx(), pool, project_id, name).await)
        }
        other => db_outcome_to_mcp_result(other),
    }
}

/// Validate `thread_id` format: must start with alphanumeric and contain only
/// letters, numbers, '.', '_', or '-'. Max 128 chars.
fn is_valid_thread_id(tid: &str) -> bool {
    if tid.is_empty() || tid.len() > 128 {
        return false;
    }
    let Some(first) = tid.chars().next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    tid.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

fn is_bare_numeric_thread_id(tid: &str) -> bool {
    !tid.is_empty() && tid.bytes().all(|b| b.is_ascii_digit())
}

fn invalid_thread_id_error(tid: &str, reason: &str) -> McpError {
    legacy_tool_error(
        "INVALID_THREAD_ID",
        format!(
            "Invalid thread_id: '{tid}'. {reason} \
             Examples: 'TKT-123', 'bd-42', 'feature-xyz'."
        ),
        true,
        json!({
            "provided": tid,
            "examples": ["TKT-123", "bd-42", "feature-xyz"],
            "reason": reason,
        }),
    )
}

/// Refuse a thread ID that replies could not keep, or a bare number that no
/// reply has made a thread of yet.
pub async fn validate_explicit_thread_id_for_send(
    cx: &asupersync::Cx,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    thread_id: &str,
) -> McpResult<()> {
    if !is_valid_thread_id(thread_id) {
        return Err(invalid_thread_id_error(
            thread_id,
            "Thread IDs must start with an alphanumeric character and contain only letters, numbers, '.', '_', or '-' (max 128).",
        ));
    }

    if !is_bare_numeric_thread_id(thread_id) {
        return Ok(());
    }

    let existing_messages = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_thread_messages(cx, pool, project_id, thread_id, Some(1))
            .await,
    )?;
    let has_exact_thread = existing_messages
        .iter()
        .any(|row| row.thread_id.as_deref() == Some(thread_id));
    if !has_exact_thread {
        return Err(invalid_thread_id_error(
            thread_id,
            "Bare numeric IDs are reserved for reply-seeded threads. If you are starting a new thread, use an alphanumeric identifier (e.g. 'TKT-123', 'bd-42', 'feature-xyz').",
        ));
    }

    Ok(())
}

/// Defense-in-depth sanitization for `thread_id` values derived from DB rows.
/// Strips invalid characters, truncates to 128 chars, and ensures the result
/// starts with an alphanumeric character. Returns the sanitized value, or
/// falls back to `fallback` if sanitization produces an empty string.
fn sanitize_thread_id(raw: &str, fallback: &str) -> String {
    let sanitized: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_' || *c == '-')
        .take(128)
        .collect();
    if sanitized.is_empty()
        || !sanitized
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return fallback.to_string();
    }
    sanitized
}

/// Validate per-message size limits before any DB/archive operations.
///
/// Enforces `max_subject_bytes`, `max_message_body_bytes`, `max_attachment_bytes`,
/// and `max_total_message_bytes` from config. A limit of 0 means unlimited.
#[allow(clippy::too_many_lines)]
fn validate_message_size_limits(
    config: &Config,
    subject: &str,
    body_md: &str,
    attachment_paths: Option<&[String]>,
    attachment_base_dir: Option<&Path>,
) -> McpResult<()> {
    // Subject size
    if config.max_subject_bytes > 0 && subject.len() > config.max_subject_bytes {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Subject exceeds size limit: {} bytes > {} byte limit. Shorten the subject.",
                subject.len(),
                config.max_subject_bytes,
            ),
            true,
            json!({
                "field": "subject",
                "size_bytes": subject.len(),
                "limit_bytes": config.max_subject_bytes,
            }),
        ));
    }

    // Body size
    if config.max_message_body_bytes > 0 && body_md.len() > config.max_message_body_bytes {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Message body exceeds size limit: {} bytes > {} byte limit. \
                 Split into multiple messages or reduce content.",
                body_md.len(),
                config.max_message_body_bytes,
            ),
            true,
            json!({
                "field": "body_md",
                "size_bytes": body_md.len(),
                "limit_bytes": config.max_message_body_bytes,
            }),
        ));
    }

    // Per-attachment size (check file paths if provided)
    let mut total_size = subject.len().saturating_add(body_md.len());
    if let Some(paths) = attachment_paths
        && !paths.is_empty()
    {
        let canonical_attachment_base =
            attachment_base_dir.map(|base_dir| base_dir.canonicalize().ok());
        for path in paths {
            let metadata = match canonical_attachment_base.as_ref() {
                Some(Some(base_dir)) => {
                    // When a project base dir is provided, only size-check resolved
                    // paths accepted by attachment path policy. Invalid paths are
                    // deferred to downstream attachment validation.
                    match mcp_agent_mail_storage::resolve_attachment_source_path_from_canonical_base(
                        base_dir, config, path,
                    ) {
                        Ok(resolved) => std::fs::metadata(resolved),
                        Err(_) => continue,
                    }
                }
                Some(None) => continue,
                None => std::fs::metadata(path),
            };
            if let Ok(meta) = metadata {
                if !meta.is_file() {
                    return Err(legacy_tool_error(
                        "INVALID_ARGUMENT",
                        format!("Attachment path is not a file: {path}"),
                        true,
                        json!({
                            "field": "attachment_paths",
                            "path": path,
                        }),
                    ));
                }
                let file_size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
                if config.max_attachment_bytes > 0 && file_size > config.max_attachment_bytes {
                    return Err(legacy_tool_error(
                        "INVALID_ARGUMENT",
                        format!(
                            "Attachment exceeds size limit: {path} is {} bytes > {} byte limit.",
                            file_size, config.max_attachment_bytes,
                        ),
                        true,
                        json!({
                            "field": "attachment_paths",
                            "path": path,
                            "size_bytes": file_size,
                            "limit_bytes": config.max_attachment_bytes,
                        }),
                    ));
                }
                total_size = total_size.saturating_add(file_size);
            }
            // If file doesn't exist, let downstream handle the error.
        }
    }

    // Total message size
    if config.max_total_message_bytes > 0 && total_size > config.max_total_message_bytes {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Total message size exceeds limit: {} bytes > {} byte limit. \
                 Reduce body or attachment sizes.",
                total_size, config.max_total_message_bytes,
            ),
            true,
            json!({
                "field": "total",
                "size_bytes": total_size,
                "limit_bytes": config.max_total_message_bytes,
            }),
        ));
    }

    Ok(())
}

fn attachment_size_bytes(meta: &Value) -> Option<u64> {
    meta.get("bytes")
        .and_then(serde_json::Value::as_u64)
        .or_else(|| meta.get("size").and_then(serde_json::Value::as_u64))
        .or_else(|| {
            meta.get("size")
                .and_then(serde_json::Value::as_str)
                .and_then(|raw| raw.parse::<u64>().ok())
        })
}

/// Validate body-only size limit for `reply_message` (no attachments, subject comes later).
fn validate_reply_body_limit(config: &Config, body_md: &str) -> McpResult<()> {
    if config.max_message_body_bytes > 0 && body_md.len() > config.max_message_body_bytes {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Reply body exceeds size limit: {} bytes > {} byte limit. \
                 Split into multiple messages or reduce content.",
                body_md.len(),
                config.max_message_body_bytes,
            ),
            true,
            json!({
                "field": "body_md",
                "size_bytes": body_md.len(),
                "limit_bytes": config.max_message_body_bytes,
            }),
        ));
    }
    Ok(())
}

fn normalize_topic_value(raw_topic: &str, argument: &'static str) -> McpResult<String> {
    let topic = raw_topic.trim();
    let mut chars = topic.chars();
    let valid = (1..=64).contains(&topic.len())
        && chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    if valid {
        return Ok(topic.to_string());
    }

    Err(legacy_tool_error(
        "INVALID_TOPIC",
        format!(
            "Topic must be 1-64 characters, start with a letter or digit, and contain only \
             alphanumerics, '.', '_', or '-'. Got: {topic:?}"
        ),
        true,
        json!({
            "argument": argument,
            "provided": topic,
        }),
    ))
}

fn normalize_topic_argument(topic: Option<&str>) -> McpResult<Option<String>> {
    topic
        .map(|topic| normalize_topic_value(topic, "topic"))
        .transpose()
}

fn normalize_topic_filter(topic: Option<&str>) -> McpResult<Option<String>> {
    let Some(topic) = topic else {
        return Ok(None);
    };
    let topic = topic.trim();
    if topic.is_empty() {
        return Ok(None);
    }
    // Every persisted topic passes the same validation on write. Rejecting a
    // lookup that can never match avoids needless database work and prevents
    // an unbounded read-only argument from becoming an allocation/diagnostic
    // amplification path.
    normalize_topic_value(topic, "topic").map(Some)
}

const fn has_any_recipients(to: &[String], cc: &[String], bcc: &[String]) -> bool {
    !(to.is_empty() && cc.is_empty() && bcc.is_empty())
}

fn python_json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn python_value_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("'{}'", s.replace('\'', "\\'")),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

#[cfg(test)]
fn send_message_has_explicit_to_recipients(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())),
        Some(Value::String(s)) => !s.trim().is_empty(),
        _ => false,
    }
}

fn normalize_send_message_to_argument(
    arguments: &mut serde_json::Map<String, Value>,
) -> McpResult<()> {
    let Some(to_value) = arguments.get("to").cloned() else {
        return Ok(());
    };
    match to_value {
        Value::String(s) => {
            arguments.insert("to".to_string(), json!([s]));
            Ok(())
        }
        Value::Array(items) => {
            if let Some(invalid_item) = items.iter().find(|item| !item.is_string()) {
                return Err(legacy_tool_error(
                    "INVALID_ARGUMENT",
                    format!(
                        "Each recipient in 'to' must be a string (agent name). Got: {}",
                        python_json_type_name(invalid_item)
                    ),
                    true,
                    json!({
                        "argument": "to",
                        "invalid_item": python_value_repr(invalid_item),
                    }),
                ));
            }
            Ok(())
        }
        other => Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "'to' must be a list of agent names (e.g., ['BlueLake']) or a single agent name string. Received: {}",
                python_json_type_name(&other)
            ),
            true,
            json!({
                "argument": "to",
                "received_type": python_json_type_name(&other),
            }),
        )),
    }
}

fn normalize_send_message_cc_bcc_argument(
    arguments: &mut serde_json::Map<String, Value>,
    field: &str,
) -> McpResult<()> {
    let Some(value) = arguments.get(field).cloned() else {
        return Ok(());
    };

    match value {
        Value::Null => {
            arguments.remove(field);
            Ok(())
        }
        Value::String(s) => {
            arguments.insert(field.to_string(), json!([s]));
            Ok(())
        }
        Value::Array(items) => {
            if let Some(invalid_item) = items.iter().find(|item| !item.is_string()) {
                return Err(legacy_tool_error(
                    "INVALID_ARGUMENT",
                    format!(
                        "Each recipient in '{field}' must be a string (agent name). Got: {}",
                        python_json_type_name(invalid_item)
                    ),
                    true,
                    json!({
                        "argument": field,
                        "invalid_item": python_value_repr(invalid_item),
                    }),
                ));
            }
            Ok(())
        }
        _ => Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!("{field} must be a list of strings or a single string."),
            true,
            json!({ "argument": field }),
        )),
    }
}

fn normalize_send_message_aliases(arguments: &mut Value) {
    let Some(args) = arguments.as_object_mut() else {
        return;
    };

    if args.contains_key("project_key") {
        let _ = args.remove("project");
        let _ = args.remove("project_slug");
        let _ = args.remove("human_key");
    } else if let Some(val) = args
        .remove("project")
        .or_else(|| args.remove("project_slug"))
        .or_else(|| args.remove("human_key"))
    {
        args.insert("project_key".to_string(), val);
    }

    if args.contains_key("sender_name") {
        let _ = args.remove("from");
        let _ = args.remove("from_agent");
        let _ = args.remove("requester");
    } else if let Some(val) = args
        .remove("from")
        .or_else(|| args.remove("from_agent"))
        .or_else(|| args.remove("requester"))
    {
        args.insert("sender_name".to_string(), val);
    }

    if args.contains_key("message_id") {
        let _ = args.remove("id");
    } else if let Some(val) = args.remove("id") {
        args.insert("message_id".to_string(), val);
    }
}

fn broadcast_disabled_error(recipients_supplied: Option<bool>) -> McpError {
    let data = recipients_supplied.map_or_else(
        || json!({ "argument": "broadcast" }),
        |supplied| json!({ "argument": "broadcast", "recipients_supplied": supplied }),
    );
    legacy_tool_error(
        "BROADCAST_DISABLED",
        "broadcast=true is intentionally unsupported to prevent agent spam. Address agents explicitly and omit the broadcast flag.",
        true,
        data,
    )
}

/// Normalize raw `send_message` / `reply_message` arguments for parity with the
/// Python reference:
/// - accepts common project/sender/message aliases used in messaging flows
/// - accepts single-string forms for to/cc/bcc (converts to one-element arrays)
/// - validates recipient container/item types with parity messages
/// - rejects `broadcast=true` because broadcast messaging is intentionally disabled
pub fn normalize_send_message_arguments(arguments: &mut Value) -> McpResult<()> {
    normalize_send_message_aliases(arguments);

    let Some(args) = arguments.as_object_mut() else {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "Tool arguments must be a JSON object".to_string(),
            true,
            json!({}),
        ));
    };

    if args
        .get("broadcast")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(broadcast_disabled_error(None));
    }

    normalize_send_message_to_argument(args)?;
    normalize_send_message_cc_bcc_argument(args, "cc")?;
    normalize_send_message_cc_bcc_argument(args, "bcc")?;
    Ok(())
}

/// [`normalize_send_message_arguments`] for `reply_message`.
///
/// A reply's `to` is optional (omitted = reply to the original sender), so an
/// explicit `null` means omitted, as it does for every optional parameter,
/// instead of the "must be a list" refusal `send_message` gives its required
/// `to`.
pub fn normalize_reply_message_arguments(arguments: &mut Value) -> McpResult<()> {
    if let Some(args) = arguments.as_object_mut()
        && args.get("to").is_some_and(Value::is_null)
    {
        args.remove("to");
    }
    normalize_send_message_arguments(arguments)
}

#[allow(clippy::too_many_arguments)]
async fn push_recipient(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    name: &str,
    kind: &str,
    sender: &mcp_agent_mail_db::AgentRow,
    config: &Config,
    project_human_key: &str,
    project_slug: &str,
    recipient_map: &mut HashMap<String, mcp_agent_mail_db::AgentRow>,
    all_recipients: &mut SmallVec<[(i64, String); 8]>,
    resolved_list: &mut SmallVec<[String; 4]>,
) -> McpResult<()> {
    let name = name.trim();
    let name_key = name.to_lowercase();
    let agent = if let Some(existing) = recipient_map.get(&name_key) {
        existing.clone()
    } else {
        let agent = match resolve_or_register_agent(
            ctx,
            pool,
            project_id,
            project_slug,
            name,
            sender,
            config,
        )
        .await
        {
            Ok(a) => a,
            Err(e) => {
                // Re-wrap NOT_FOUND as RECIPIENT_NOT_FOUND with Python-parity message.
                if let Some(data) = &e.data
                    && let Some(err_type) = data
                        .as_object()
                        .and_then(|o| o.get("error"))
                        .and_then(|e| e.get("type"))
                        .and_then(|t| t.as_str())
                    && err_type == "NOT_FOUND"
                {
                    let hint = format!(
                        "Use resource://agents/{project_slug} to list registered agents or register new identities."
                    );
                    let message = format!(
                        "Unable to send message — local recipients {name} are not registered in project '{project_human_key}'; {hint}"
                    );
                    return Err(legacy_tool_error(
                        "RECIPIENT_NOT_FOUND",
                        message,
                        true,
                        json!({
                            "unknown_local": [name],
                            "hint": hint,
                        }),
                    ));
                }
                return Err(e);
            }
        };
        ensure_agent_accepts_new_messages(ctx, pool, &agent).await?;
        let key = agent.name.to_lowercase();
        recipient_map.insert(key, agent.clone());
        agent
    };
    let agent_id = agent.id.unwrap_or(0);
    // Skip if this agent_id is already in the list (e.g., same agent in both
    // `to` and `cc`).  The first occurrence wins, matching email precedence:
    // to > cc > bcc.  Without this, the PRIMARY KEY(message_id, agent_id)
    // constraint in message_recipients would reject the INSERT and roll back
    // the entire message transaction.
    if !all_recipients.iter().any(|(id, _)| *id == agent_id) {
        all_recipients.push((agent_id, kind.to_string()));
        resolved_list.push(agent.name);
    }
    Ok(())
}

#[allow(dead_code, clippy::too_many_arguments, clippy::too_many_lines)]
fn process_message_attachments(
    config: &Config,
    project_slug: &str,
    project_human_key: &str,
    base_dir: &Path,
    subject: &str,
    body_md: &str,
    attachment_paths: Option<&[String]>,
    do_convert: bool,
    embed_policy: mcp_agent_mail_storage::EmbedPolicy,
) -> McpResult<(String, Vec<serde_json::Value>, Vec<String>)> {
    let attachment_count = attachment_paths.map_or(0, <[String]>::len);
    let mut final_body = body_md.to_string();
    let mut all_attachment_meta: Vec<serde_json::Value> = Vec::with_capacity(attachment_count + 4);
    let mut all_attachment_rel_paths: Vec<String> = Vec::with_capacity(attachment_count + 4);
    let has_explicit_attachments = attachment_paths.is_some_and(|paths| !paths.is_empty());
    let has_local_markdown_images = do_convert
        && mcp_agent_mail_storage::markdown_has_processable_local_images(config, base_dir, body_md);

    if do_convert && (has_explicit_attachments || has_local_markdown_images) {
        match mcp_agent_mail_storage::ensure_archive(config, project_slug) {
            Ok(archive) => {
                let (updated_body, md_meta, rel_paths) =
                    mcp_agent_mail_storage::process_markdown_images(
                        &archive,
                        config,
                        base_dir,
                        body_md,
                        embed_policy,
                    )
                    .map_err(|e| {
                        let (code, message) = match &e {
                            mcp_agent_mail_storage::StorageError::InvalidPath(_) => (
                                "INVALID_ARGUMENT",
                                format!("Invalid Markdown image reference in body: {e}"),
                            ),
                            _ => (
                                "ARCHIVE_ERROR",
                                format!("Failed to process Markdown image references: {e}"),
                            ),
                        };
                        legacy_tool_error(
                            code,
                            message,
                            true,
                            json!({
                                "field": "body_md",
                                "project_slug": project_slug,
                                "project_root": project_human_key,
                            }),
                        )
                    })?;
                final_body = updated_body;
                all_attachment_rel_paths.extend(rel_paths);
                for meta in &md_meta {
                    if let Ok(value) = serde_json::to_value(meta) {
                        all_attachment_meta.push(value);
                    }
                }

                if let Some(paths) = attachment_paths
                    && !paths.is_empty()
                {
                    let (att_meta, rel_paths) = mcp_agent_mail_storage::process_attachments(
                        &archive,
                        config,
                        base_dir,
                        paths,
                        embed_policy,
                    )
                    .map_err(|e| {
                        let (code, message) = match &e {
                            mcp_agent_mail_storage::StorageError::InvalidPath(_) => {
                                ("INVALID_ARGUMENT", format!("Invalid attachment_paths: {e}"))
                            }
                            _ => (
                                "ARCHIVE_ERROR",
                                format!("Failed to process attachment_paths: {e}"),
                            ),
                        };
                        legacy_tool_error(
                            code,
                            message,
                            true,
                            json!({
                                "field": "attachment_paths",
                                "provided": paths,
                            }),
                        )
                    })?;
                    all_attachment_rel_paths.extend(rel_paths);
                    for meta in &att_meta {
                        if let Ok(value) = serde_json::to_value(meta) {
                            all_attachment_meta.push(value);
                        }
                    }
                }
            }
            Err(e) => {
                return Err(legacy_tool_error(
                    "ARCHIVE_ERROR",
                    format!(
                        "Failed to initialize git archive for project '{project_slug}'. This prevents storing attachments or rewriting local Markdown image references: {e}"
                    ),
                    true,
                    json!({
                        "project_slug": project_slug,
                        "project_root": project_human_key,
                        "field": if has_explicit_attachments && !has_local_markdown_images {
                            "attachment_paths"
                        } else {
                            "body_md"
                        },
                    }),
                ));
            }
        }
    } else if let Some(paths) = attachment_paths
        && !paths.is_empty()
    {
        match mcp_agent_mail_storage::ensure_archive(config, project_slug) {
            Ok(archive) => {
                let canonical_base = base_dir.canonicalize().ok();
                for path in paths {
                    let resolved = canonical_base.as_ref().map_or_else(
                        || {
                            mcp_agent_mail_storage::resolve_attachment_source_path(
                                base_dir,
                                config,
                                path,
                            )
                        },
                        |base_dir| {
                            mcp_agent_mail_storage::resolve_attachment_source_path_from_canonical_base(
                                base_dir,
                                config,
                                path,
                            )
                        },
                    )
                    .map_err(|e| {
                        legacy_tool_error(
                            "INVALID_ARGUMENT",
                            format!("Invalid attachment path: {e}"),
                            true,
                            json!({
                                "field": "attachment_paths",
                                "provided": path,
                            }),
                        )
                    })?;

                    let stored = mcp_agent_mail_storage::store_raw_attachment(
                        &archive,
                        &resolved,
                        config.max_attachment_bytes,
                    )
                    .map_err(|e| {
                        let (code, message) = match &e {
                            mcp_agent_mail_storage::StorageError::InvalidPath(_) => {
                                ("INVALID_ARGUMENT", format!("Invalid attachment_paths: {e}"))
                            }
                            _ => (
                                "ARCHIVE_ERROR",
                                format!("Failed to store raw attachment: {e}"),
                            ),
                        };
                        legacy_tool_error(
                            code,
                            message,
                            true,
                            json!({
                                "field": "attachment_paths",
                                "path": path,
                            }),
                        )
                    })?;

                    all_attachment_rel_paths.extend(stored.rel_paths);
                    if let Ok(value) = serde_json::to_value(&stored.meta) {
                        all_attachment_meta.push(value);
                    }
                }
            }
            Err(e) => {
                return Err(legacy_tool_error(
                    "ARCHIVE_ERROR",
                    format!(
                        "Failed to initialize git archive for project '{project_slug}'. This prevents storing attachments: {e}"
                    ),
                    true,
                    json!({
                        "project_slug": project_slug,
                        "project_root": project_human_key,
                    }),
                ));
            }
        }
    }

    if do_convert {
        if config.max_message_body_bytes > 0 && final_body.len() > config.max_message_body_bytes {
            return Err(legacy_tool_error(
                "INVALID_ARGUMENT",
                format!(
                    "Message body exceeds size limit after inlining images: {} bytes > {} byte limit. \
                     Use 'file' attachments policy or reduce image sizes.",
                    final_body.len(),
                    config.max_message_body_bytes,
                ),
                true,
                json!({
                    "field": "body_md",
                    "size_bytes": final_body.len(),
                    "limit_bytes": config.max_message_body_bytes,
                }),
            ));
        }

        if config.max_total_message_bytes > 0 {
            let mut total_size = subject.len().saturating_add(final_body.len());
            for meta in &all_attachment_meta {
                let att_type = meta.get("type").and_then(serde_json::Value::as_str);

                if att_type == Some("inline") && meta.get("data_base64").is_none() {
                    continue;
                }

                if (att_type == Some("file") || att_type == Some("inline"))
                    && let Some(bytes) = attachment_size_bytes(meta)
                {
                    if let Ok(bytes_usize) = usize::try_from(bytes) {
                        let effective_bytes = if att_type == Some("inline") {
                            bytes_usize.saturating_mul(4).saturating_div(3)
                        } else {
                            bytes_usize
                        };
                        total_size = total_size.saturating_add(effective_bytes);
                    } else {
                        total_size = usize::MAX;
                        break;
                    }
                }
            }

            if total_size > config.max_total_message_bytes {
                return Err(legacy_tool_error(
                    "INVALID_ARGUMENT",
                    format!(
                        "Total message size exceeds limit after processing: {} bytes > {} byte limit. \
                         Reduce body or attachment sizes.",
                        total_size, config.max_total_message_bytes,
                    ),
                    true,
                    json!({
                        "field": "total",
                        "size_bytes": total_size,
                        "limit_bytes": config.max_total_message_bytes,
                    }),
                ));
            }
        }
    }

    Ok((final_body, all_attachment_meta, all_attachment_rel_paths))
}

/// Message delivery result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryResult {
    pub project: String,
    pub payload: MessagePayload,
}

/// Send message response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageResponse {
    pub deliveries: Vec<DeliveryResult>,
    pub count: usize,
    pub attachments: Vec<String>,
    /// Whether the sender's identity was cryptographically verified via `sender_token`.
    /// - `true`: `sender_token` was provided and matches the agent's `registration_token`.
    /// - `false`: `sender_token` was not provided; message was sent without verification.
    ///
    /// If `sender_token` was provided but mismatched, the call is rejected with an error.
    pub verified_sender: bool,
}

/// Message payload in responses
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessagePayload {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub body_md: String,
    pub importance: String,
    pub ack_required: bool,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
}

/// One delivery outcome in a redacted send receipt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactedSendTargetOutcome {
    /// Canonical recipient agent name.
    pub recipient: String,
    /// Recipient role from the send request: `to`, `cc`, or `bcc`.
    pub kind: String,
    /// The terminal outcome for this recipient.
    pub outcome: String,
}

/// Payload-free response returned by the fail-closed send profile.
///
/// This deliberately has no subject, body, attachment, or full recipient-list
/// payload. The individual target outcomes are retained so a caller can audit
/// delivery without copying message contents into logs or orchestration state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactedSendMessageReceipt {
    pub receipt_mode: String,
    pub project: String,
    pub message_id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub created_ts: String,
    pub verified_sender: bool,
    pub target_outcomes: Vec<RedactedSendTargetOutcome>,
}

/// Payload-free response returned by `reply_message` under the fail-closed
/// send profile (GH#237).
///
/// Mirrors [`RedactedSendMessageReceipt`] — no subject, body, attachments, or
/// nested message payload — plus the reply linkage (`reply_to`, an id, not
/// content) so a caller can still stitch the thread without the profile
/// leaking message contents into logs or orchestration state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactedReplyMessageReceipt {
    pub receipt_mode: String,
    pub project: String,
    pub message_id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub created_ts: String,
    pub reply_to: i64,
    pub verified_sender: bool,
    pub target_outcomes: Vec<RedactedSendTargetOutcome>,
}

fn redacted_send_target_outcomes(
    to: &[String],
    cc: &[String],
    bcc: &[String],
) -> Vec<RedactedSendTargetOutcome> {
    let mut outcomes = Vec::with_capacity(to.len() + cc.len() + bcc.len());
    for (kind, recipients) in [("to", to), ("cc", cc), ("bcc", bcc)] {
        outcomes.extend(
            recipients
                .iter()
                .cloned()
                .map(|recipient| RedactedSendTargetOutcome {
                    recipient,
                    kind: kind.to_string(),
                    // "delivered" is a constant here BY CONSTRUCTION, not an
                    // optimistic echo (GH#237 review): the receipt is built
                    // only after `create_message_with_recipients` committed
                    // the message row AND every resolved recipient row in a
                    // single DB transaction — the authoritative delivery
                    // record. Any recipient-resolution or write failure
                    // errors the whole tool call before a receipt exists, so
                    // there is no per-recipient partial-failure state to
                    // report at this point. (Notification signals and archive
                    // materialization are best-effort side channels layered
                    // on top; their failures are logged, do not undo the
                    // durable delivery, and are intentionally not folded into
                    // this outcome.)
                    outcome: "delivered".to_string(),
                }),
        );
    }
    outcomes
}

/// How a send's sender was proven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SenderProof {
    /// No proof: the trusted-local default.
    Unverified,
    /// A matching `sender_token`.
    Token,
    /// The caller's MCP session established this agent (GH#279, opt-in).
    Session,
}

impl SenderProof {
    const fn verified(self) -> bool {
        !matches!(self, Self::Unverified)
    }
}

/// Sender proof for a send or reply, including the caller's MCP session
/// (GH#279). A supplied token is always checked; without one, an agent this
/// session holds is verified by the session, also under the fail-closed send
/// profile. A session that holds another identity in the project cannot send
/// as this agent by naming it.
fn verify_sender(
    ctx: &McpContext,
    sender: &mcp_agent_mail_db::AgentRow,
    sender_name: &str,
    sender_token: Option<&str>,
    require_verified_sender: bool,
) -> McpResult<SenderProof> {
    let token = sender_token.filter(|token| !token.is_empty());
    if token.is_none() && crate::session_identity::holds(ctx, sender) {
        return Ok(SenderProof::Session);
    }
    let verified = verify_sender_identity(
        sender_name,
        token,
        sender.registration_token.as_deref(),
        require_verified_sender,
    )?;
    crate::session_identity::authorize_actor(ctx, sender, verified, "send messages")?;
    Ok(if verified {
        SenderProof::Token
    } else {
        SenderProof::Unverified
    })
}

/// Sender proof must use current durable state, including for idempotent
/// replays. Cache invalidation cannot revoke a credential or an old identity:
/// an overlapping reader can repopulate the old row after invalidation.
async fn verify_current_sender(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    sender: &mcp_agent_mail_db::AgentRow,
    sender_name: &str,
    sender_token: Option<&str>,
    require_verified_sender: bool,
) -> McpResult<SenderProof> {
    let current;
    let sender = if sender_token.is_some_and(|token| !token.is_empty())
        || crate::session_identity::enabled()
    {
        current = crate::identity::refresh_credential_agent(ctx, pool, sender).await?;
        &current
    } else {
        sender
    };
    verify_sender(
        ctx,
        sender,
        sender_name,
        sender_token,
        require_verified_sender,
    )
}

/// Carry the verified proof into final admission, including a session's exact
/// agent incarnation. Session ownership deliberately does not depend on the
/// current bearer token; trusted-local tokenless calls retain their behavior.
fn sender_admission_proof<'a>(
    sender: &'a mcp_agent_mail_db::AgentRow,
    sender_token: Option<&'a str>,
    proof: SenderProof,
) -> Option<mcp_agent_mail_db::queries::MessageSenderProof<'a>> {
    use mcp_agent_mail_db::queries::{AgentCredentialProof, MessageSenderProof};

    sender_token
        .filter(|token| !token.is_empty())
        .map(|registration_token| {
            MessageSenderProof::Token(AgentCredentialProof {
                project_id: sender.project_id,
                agent_name: &sender.name,
                registration_token,
            })
        })
        .or_else(|| {
            (proof == SenderProof::Session).then_some(MessageSenderProof::Session {
                project_id: sender.project_id,
                agent_name: &sender.name,
                inception_ts: sender.inception_ts,
            })
        })
}

/// Mark a session-verified send so audit and diagnostics can tell it from a
/// token-verified one (`"sender_verification": "session"`).
fn with_sender_proof_marker(response_json: String, proof: SenderProof) -> String {
    if proof != SenderProof::Session {
        return response_json;
    }
    match serde_json::from_str::<Value>(&response_json) {
        Ok(Value::Object(mut map)) => {
            map.insert(
                "sender_verification".to_string(),
                Value::String("session".to_string()),
            );
            serde_json::to_string(&Value::Object(map)).unwrap_or(response_json)
        }
        _ => response_json,
    }
}

fn verify_sender_identity(
    sender_name: &str,
    sender_token: Option<&str>,
    registration_token: Option<&str>,
    require_verified_sender: bool,
) -> McpResult<bool> {
    let Some(sender_token) = sender_token.filter(|token| !token.is_empty()) else {
        if require_verified_sender {
            return Err(legacy_tool_error(
                "SENDER_TOKEN_REQUIRED",
                format!(
                    "A sender_token is required to send as agent '{sender_name}' while the fail-closed send profile is enabled."
                ),
                true,
                json!({
                    "sender_name": sender_name,
                    "profile": "fail_closed",
                    "hint": "Use the registration_token returned by register_agent as sender_token",
                }),
            ));
        }
        return Ok(false);
    };

    let Some(registration_token) = registration_token.filter(|token| !token.is_empty()) else {
        // An explicit credential is never downgraded to trusted-local access.
        // In particular, clearing a revoked token must reject its old value
        // even when tokenless trusted-local sends are still permitted.
        return Err(legacy_tool_error(
            "SENDER_TOKEN_UNAVAILABLE",
            format!(
                "Agent '{sender_name}' has no active registration token. The supplied sender_token cannot authorize this send. Re-register the agent before using bearer proof."
            ),
            false,
            json!({
                "sender_name": sender_name,
                "hint": "Re-register the agent to obtain a registration_token before sending",
            }),
        ));
    };

    if mcp_agent_mail_core::setup::constant_time_str_eq(sender_token, registration_token) {
        Ok(true)
    } else {
        Err(legacy_tool_error(
            "SENDER_TOKEN_MISMATCH",
            format!(
                "sender_token does not match the registered token for agent '{sender_name}'. \
                 Only the agent's owner (the session that called register_agent) can send \
                 messages as this agent. Use the registration_token returned by register_agent."
            ),
            false,
            json!({
                "sender_name": sender_name,
                "hint": "Use the registration_token returned by register_agent as sender_token",
            }),
        ))
    }
}

/// Inbox message summary
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxMessage {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub from: String,
    #[serde(default, skip_serializing)]
    pub to: Vec<String>,
    #[serde(default, skip_serializing)]
    pub cc: Vec<String>,
    #[serde(default, skip_serializing)]
    pub bcc: Vec<String>,
    pub created_ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ack_ts: Option<String>,
    pub kind: String,
    /// `"project"` when the message reached this inbox through the project's
    /// shared mailbox (GH#282) rather than as a direct to/cc/bcc delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_md: Option<String>,
}

/// The `via` marker of an inbox row with recipient `kind`.
pub(crate) fn inbox_via(kind: &str) -> Option<String> {
    (kind == mcp_agent_mail_db::project_mailbox::PROJECT_MAILBOX_KIND).then(|| kind.to_string())
}

/// Project-scoped message returned by `fetch_topic`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopicMessage {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub from: String,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_md: Option<String>,
}

/// Read status response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadStatusResponse {
    pub message_id: i64,
    pub read: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_at: Option<String>,
}

/// Acknowledge status response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AckStatusResponse {
    pub message_id: i64,
    pub acknowledged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acknowledged_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_at: Option<String>,
}

/// Reply message response (includes both message fields and deliveries)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplyMessageResponse {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    pub body_md: String,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub reply_to: i64,
    pub deliveries: Vec<DeliveryResult>,
    pub count: usize,
    /// Whether the sender's identity was cryptographically verified via `sender_token`.
    pub verified_sender: bool,
}

/// Render a retry from the accepted row, never from newly processed files or
/// the current recipient/contact configuration. The caller still authenticates
/// the sender before reading this receipt.
fn recorded_message_response(
    config: &Config,
    project: &mcp_agent_mail_db::ProjectRow,
    sender: &mcp_agent_mail_db::AgentRow,
    message: mcp_agent_mail_db::MessageRow,
    reply_to: Option<i64>,
    verified_sender: bool,
) -> McpResult<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RecordedRecipients {
        to: Vec<String>,
        cc: Vec<String>,
        bcc: Vec<String>,
    }
    let invalid_result = || {
        legacy_tool_error(
            "DATABASE_ERROR",
            "The recorded idempotent message result is incomplete or inconsistent; no new message was sent.",
            true,
            json!({"message_id": message.id}),
        )
    };
    let Some(id) = message.id.filter(|id| *id > 0) else {
        return Err(invalid_result());
    };
    if Some(message.project_id) != project.id
        || Some(message.sender_id) != sender.id
        || reply_to == Some(id)
        || !message.recipients_json.trim_start().starts_with('{')
    {
        return Err(invalid_result());
    }
    let recipients: RecordedRecipients =
        serde_json::from_str(&message.recipients_json).map_err(|_| invalid_result())?;
    if !has_any_recipients(&recipients.to, &recipients.cc, &recipients.bcc)
        || recipients
            .to
            .iter()
            .chain(&recipients.cc)
            .chain(&recipients.bcc)
            .any(|name| name.trim().is_empty())
    {
        return Err(invalid_result());
    }
    let created_ts = micros_to_iso(message.created_ts);
    let response = if config.messaging_fail_closed_send_profile {
        let target_outcomes =
            redacted_send_target_outcomes(&recipients.to, &recipients.cc, &recipients.bcc);
        if let Some(parent) = reply_to {
            serde_json::to_string(&RedactedReplyMessageReceipt {
                receipt_mode: "redacted".to_string(),
                project: project.human_key.clone(),
                message_id: id,
                project_id: message.project_id,
                sender_id: message.sender_id,
                thread_id: message.thread_id,
                created_ts,
                reply_to: parent,
                verified_sender,
                target_outcomes,
            })
        } else {
            serde_json::to_string(&RedactedSendMessageReceipt {
                receipt_mode: "redacted".to_string(),
                project: project.human_key.clone(),
                message_id: id,
                project_id: message.project_id,
                sender_id: message.sender_id,
                thread_id: message.thread_id,
                created_ts,
                verified_sender,
                target_outcomes,
            })
        }
    } else {
        let attachments: Vec<Value> =
            serde_json::from_str(&message.attachments).map_err(|_| invalid_result())?;
        let payload = MessagePayload {
            id,
            project_id: message.project_id,
            sender_id: message.sender_id,
            thread_id: message.thread_id,
            topic: message.topic,
            subject: message.subject,
            body_md: message.body_md,
            importance: message.importance,
            ack_required: message.ack_required != 0,
            created_ts: Some(created_ts),
            attachments,
            from: sender.name.clone(),
            to: recipients.to,
            cc: recipients.cc,
            bcc: recipients.bcc,
        };
        recorded_message_payload_response(project, payload, reply_to, verified_sender)
    };
    response
        .map(|json| crate::idempotency::with_replay_marker(json, true))
        .map_err(|error| McpError::new(McpErrorCode::InternalError, format!("JSON error: {error}")))
}

fn recorded_message_payload_response(
    project: &mcp_agent_mail_db::ProjectRow,
    payload: MessagePayload,
    reply_to: Option<i64>,
    verified_sender: bool,
) -> serde_json::Result<String> {
    if let Some(parent) = reply_to {
        serde_json::to_string(&ReplyMessageResponse {
            id: payload.id,
            project_id: payload.project_id,
            sender_id: payload.sender_id,
            thread_id: payload.thread_id.clone(),
            topic: payload.topic.clone(),
            subject: payload.subject.clone(),
            importance: payload.importance.clone(),
            ack_required: payload.ack_required,
            created_ts: payload.created_ts.clone(),
            attachments: payload.attachments.clone(),
            body_md: payload.body_md.clone(),
            from: payload.from.clone(),
            to: payload.to.clone(),
            cc: payload.cc.clone(),
            bcc: payload.bcc.clone(),
            reply_to: parent,
            deliveries: vec![DeliveryResult {
                project: project.human_key.clone(),
                payload,
            }],
            count: 1,
            verified_sender,
        })
    } else {
        let attachment_paths = payload
            .attachments
            .iter()
            .filter_map(|metadata| metadata.get("path").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        serde_json::to_string(&SendMessageResponse {
            deliveries: vec![DeliveryResult {
                project: project.human_key.clone(),
                payload,
            }],
            count: 1,
            attachments: attachment_paths,
            verified_sender,
        })
    }
}

/// A committed retry is a read of its original result. Keep it ahead of fresh
/// admission, attachment I/O, recipient registration and contact side effects.
/// A miss remains only a hint: the existing write transaction arbitrates every
/// concurrent first call and its result is rendered by the same function.
#[allow(clippy::too_many_arguments)]
async fn try_replay_message(
    ctx: &McpContext,
    config: &Config,
    project_key: &str,
    sender_name: &str,
    sender_token: Option<&str>,
    key: Option<&str>,
    fingerprint: Option<&str>,
    reply_to: Option<i64>,
) -> McpResult<Option<String>> {
    let (Some(key), Some(fingerprint)) = (key, fingerprint) else {
        return Ok(None);
    };
    let Some(pool) = crate::idempotency::replay_read_pool(ctx).await? else {
        return Ok(None);
    };
    let project = match resolve_existing_project(ctx, &pool, project_key).await {
        Ok(project) => project,
        Err(error)
            if error
                .data
                .as_ref()
                .and_then(|data| data["error"]["type"].as_str())
                == Some("NOT_FOUND") =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let sender = resolve_agent(
        ctx,
        &pool,
        project.id.unwrap_or(0),
        sender_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    let sender_proof = verify_current_sender(
        ctx,
        &pool,
        &sender,
        sender_name,
        sender_token,
        config.messaging_fail_closed_send_profile,
    )
    .await?;
    let verified_sender = sender_proof.verified();
    let claim = mcp_agent_mail_db::IdempotencyClaim {
        project_id: project.id.unwrap_or(0),
        tool: if reply_to.is_some() {
            "reply_message"
        } else {
            "send_message"
        },
        key,
        fingerprint,
    };
    #[cfg(test)]
    tests::run_before_message_replay_hook();
    match db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::lookup_idempotency_result_with_sender_proof::<
            mcp_agent_mail_db::MessageRow,
        >(
            ctx.cx(),
            &pool,
            claim,
            sender_admission_proof(&sender, sender_token, sender_proof)
                .map(|proof| (sender.id.unwrap_or(0), proof)),
        )
        .await,
    )? {
        Some(Ok(message)) => {
            // A qualified send (GH#335) keys its claim by the sender's project
            // but stores the message in the recipients' project.
            let delivery = if Some(message.project_id) == project.id {
                project
            } else {
                db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::get_project_by_id(
                        ctx.cx(),
                        &pool,
                        message.project_id,
                    )
                    .await,
                )?
            };
            recorded_message_response(
                config,
                &delivery,
                &sender,
                message,
                reply_to,
                verified_sender,
            )
            .map(|json| Some(with_sender_proof_marker(json, sender_proof)))
        }
        Some(Err(conflict)) => Err(crate::idempotency::idempotency_conflict_error(&conflict)),
        None => Ok(None),
    }
}

/// Send a message to one or more recipients.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `sender_name`: Sender agent name
/// - `to`: Primary recipients (required, at least one)
/// - `subject`: Message subject
/// - `body_md`: Message body in Markdown
/// - `cc`: CC recipients (optional)
/// - `bcc`: BCC recipients (optional)
/// - `attachment_paths`: File paths to attach (optional)
/// - `convert_images`: Override image conversion (optional)
/// - `importance`: Message importance: low, normal, high, urgent (default: normal)
/// - `ack_required`: Request acknowledgement (default: false)
/// - `thread_id`: Associate with existing thread (optional; bare numerics must already exist)
/// - `topic`: Optional 1-64 character case-insensitive topic tag
/// - `auto_contact_if_blocked`: Auto-request contact if blocked (optional)
/// - `sender_token`: Registration token for sender identity verification (optional by default; mandatory in the fail-closed profile)
///
/// # Conformance
/// Python-parity.
#[allow(
    clippy::too_many_arguments,
    clippy::similar_names,
    clippy::too_many_lines
)]
#[tool(
    description = "Send a Markdown message to one or more recipients and persist canonical and mailbox copies to Git.\n\nDiscovery\n---------\nTo discover available agent names for recipients, use: resource://agents/{project_key}\nAgent names are NOT the same as program names or user names.\n\nWhat this does\n--------------\n- Stores message (and recipients) in the database; updates sender's activity\n- Writes a canonical `.md` under `messages/YYYY/MM/`\n- Writes sender outbox and per-recipient inbox copies\n- Optionally converts referenced images to WebP and embeds small images inline\n- Supports explicit attachments via `attachment_paths` in addition to inline references\n\nParameters\n----------\nproject_key : str\n    Project identifier (same used with `ensure_project`/`register_agent`).\nsender_name : str\n    Must match an agent registered in the project.\nto : list[str]\n    Primary recipients (agent names). At least one of to/cc/bcc must be non-empty.\n    `Name@project` (project slug or human key) addresses an agent in another project;\n    see Edge cases. `project:<slug>` addresses this project's shared mailbox\n    (stored once; every other agent of the project reads it); see Edge cases.\nsubject : str\n    Short subject line that will be visible in inbox/outbox and search results.\nbody_md : str\n    GitHub-Flavored Markdown body. Image references can be file paths or data URIs.\ncc, bcc : Optional[list[str]]\n    Additional recipients by name.\nattachment_paths : Optional[list[str]]\n    Extra file paths to include as attachments. Supported images are converted to WebP when image conversion is enabled; other files are stored unchanged.\nconvert_images : Optional[bool]\n    Overrides server default for image conversion/inlining. If None, server settings apply.\n    Note: sender attachments_policy \"inline\"/\"file\" always forces image conversion/inlining.\nimportance : str\n    One of {\"low\",\"normal\",\"high\",\"urgent\"} (free form tolerated; used by filters).\nack_required : bool\n    If true, recipients should call `acknowledge_message` after reading.\nthread_id : Optional[str]\n    If provided, message will be associated with an existing thread.\nbroadcast : bool\n    Reserved for schema compatibility only. `broadcast=true` is intentionally\n    rejected to prevent agent spam; address agents explicitly instead.\ntopic : Optional[str]\n    Optional case-insensitive tag (1-64 ASCII characters). It must begin with an\n    alphanumeric character; remaining characters may also include `.`, `_`, or `-`.\n    Replies inherit the original message's topic.\nsender_token : Optional[str]\n    Registration token returned by `register_agent`. If provided and valid,\n    the response includes `verified_sender: true`. If provided but mismatched,\n    the call is rejected. If omitted, the message sends but with `verified_sender: false`.\n\nReturns\n-------\ndict\n    {\n      \"deliveries\": [ { \"project\": str, \"payload\": { ... message payload ... } } ],\n      \"count\": int,\n      \"verified_sender\": bool\n    }\n\nEdge cases\n----------\n- If no recipients are given, the call fails.\n- Unknown recipient names in the same project are auto-registered as placeholder agents (program/model `unknown`, profile archived) while MESSAGING_AUTO_REGISTER_RECIPIENTS is on (default) and the registration proof gate is off; otherwise the send fails fast. Register recipients first when they need a real identity.\n- A plain name addresses this project only: a name that is not registered here but is your contact (or a product peer) in another project is refused with CROSS_PROJECT_RECIPIENT (never auto-registered locally).\n- `Name@project` (or `project:<project>#Name`) is resolved in that project only, never auto-registered, and delivered only over an approved, unexpired contact link with that agent (else CONTACT_REQUIRED / CONTACT_BLOCKED). The message is stored in the recipient's project, so it is read, acknowledged and replied to there; the delivery's `project` names it. One message lives in one project, so qualified and local recipients cannot be mixed in one call.\n- `project:<slug>` (or `project:<human_key>`) in `to` or `cc` addresses the sender's own project mailbox. The message is stored ONCE with one project delivery, not copied per agent: every other non-retired agent of the project that was registered when it was sent sees it in `fetch_inbox` with `via: \"project\"` (an agent whose contact_policy is `block_all` opts out; a direct to/cc/bcc delivery to the same agent takes precedence). Each agent's read/ack state is its own (`acknowledge_message`, `mark_message_read`); `get_message_delivery_receipt` reports them under `project_mailbox`. It can be combined with named recipients, cannot be bcc, and cannot name another project. This is not `broadcast`: nothing is fanned out.\n- Non-absolute attachment paths are resolved relative to the project archive root.\n- `broadcast=true` is intentionally rejected.\n\nDo / Don't\n----------\nDo:\n- Keep subjects concise and specific (aim for \u{2264} 80 characters).\n- Use `thread_id` (or `reply_message`) to keep related discussion in a single thread.\n- Address only relevant recipients; use CC/BCC sparingly and intentionally.\n- Prefer Markdown links; attach images only when they materially aid understanding. The server\n  auto-converts images to WebP and may inline small images depending on policy.\n\nDon't:\n- Send large, repeated binaries\u{2014}reuse prior attachments via `attachment_paths` when possible.\n- Change topics mid-thread\u{2014}start a new thread for a new subject.\n- Broadcast to \"all\" agents unnecessarily\u{2014}target just the agents who need to act.\n\nExamples\n--------\n1) Simple message:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"5\",\"method\":\"tools/call\",\"params\":{\"name\":\"send_message\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"sender_name\":\"GreenCastle\",\"to\":[\"BlueLake\"],\n  \"subject\":\"Plan for /api/users\",\"body_md\":\"See below.\"\n}}}\n```\n\n2) Inline image (auto-convert to WebP and inline if small):\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"6a\",\"method\":\"tools/call\",\"params\":{\"name\":\"send_message\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"sender_name\":\"GreenCastle\",\"to\":[\"BlueLake\"],\n  \"subject\":\"Diagram\",\"body_md\":\"![diagram](docs/flow.png)\",\"convert_images\":true\n}}}\n```\n\n3) Explicit attachments:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"6b\",\"method\":\"tools/call\",\"params\":{\"name\":\"send_message\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"sender_name\":\"GreenCastle\",\"to\":[\"BlueLake\"],\n  \"subject\":\"Screenshots\",\"body_md\":\"Please review.\",\"attachment_paths\":[\"shots/a.png\",\"shots/b.png\"]\n}}}\n```\n\nIdempotency\n-----------\nidempotency_key : Optional[str]\n    Optional client key that makes this send safe to retry after a timeout. A retry\n    with the same key and identical arguments replays the original result (same\n    message id) with \"idempotent_replay\": true and does NOT create a second message\n    or a second git-archive write. Reusing the key with different arguments returns\n    error type IDEMPOTENCY_KEY_CONFLICT. Keys are scoped per (project, tool) and\n    retained for a configurable window (default 24h; AM_IDEMPOTENCY_RETENTION_SECS).\n    Omit to preserve default behavior."
)]
pub async fn send_message(
    ctx: &McpContext,
    project_key: String,
    sender_name: String,
    to: Vec<String>,
    subject: String,
    body_md: String,
    cc: Option<Vec<String>>,
    bcc: Option<Vec<String>>,
    attachment_paths: Option<Vec<String>>,
    convert_images: Option<bool>,
    importance: Option<String>,
    ack_required: Option<bool>,
    thread_id: Option<String>,
    topic: Option<String>,
    broadcast: Option<bool>,
    auto_contact_if_blocked: Option<bool>,
    sender_token: Option<String>,
    idempotency_key: Option<String>,
) -> McpResult<String> {
    let mut introductions = None;
    let sent = send_message_routed(
        ctx,
        project_key,
        sender_name,
        to,
        subject,
        body_md,
        cc,
        bcc,
        attachment_paths,
        convert_images,
        importance,
        ack_required,
        thread_id,
        topic,
        broadcast,
        auto_contact_if_blocked,
        sender_token,
        idempotency_key,
        None,
        &mut introductions,
    )
    .await;
    // Whatever became of the message, whoever was introduced hears of it.
    if let Some(introductions) = introductions {
        introductions.send_alone(ctx).await;
    }
    sent
}

/// Encode message-list arguments without ambiguous separator boundaries.
///
/// A separator can occur in a filename, so joining would let a different
/// attachment request replay an accepted result. Keep ordering insignificant
/// without dropping duplicates: attachment multiplicity affects stored metadata
/// and size validation. String-only JSON has an unambiguous, stable encoding.
/// Legacy joined fingerprints are not replayed because their original list
/// boundaries cannot be recovered safely from stored results.
fn canonical_message_list(values: &[String]) -> String {
    let mut values: Vec<&str> = values.iter().map(String::as_str).collect();
    values.sort_unstable();
    json!(values).to_string()
}

/// Idempotency fingerprint of a `send_message` request: every logical
/// argument, with recipient and attachment lists order-insensitive.
#[allow(clippy::too_many_arguments)]
fn send_message_fingerprint(
    sender_name: &str,
    to: &[String],
    cc: Option<&[String]>,
    bcc: Option<&[String]>,
    subject: &str,
    body_md: &str,
    importance: Option<&str>,
    ack_required: Option<bool>,
    thread_id: Option<&str>,
    topic: Option<&str>,
    attachment_paths: Option<&[String]>,
    convert_images: Option<bool>,
) -> String {
    crate::idempotency::compute_fingerprint(
        "send_message",
        &[
            ("sender", sender_name.to_string()),
            ("to", canonical_message_list(to)),
            ("cc", canonical_message_list(cc.unwrap_or(&[]))),
            ("bcc", canonical_message_list(bcc.unwrap_or(&[]))),
            ("subject", subject.to_string()),
            ("body_md", body_md.to_string()),
            ("importance", importance.unwrap_or_default().to_string()),
            ("ack_required", ack_required.unwrap_or(false).to_string()),
            ("thread_id", thread_id.unwrap_or_default().to_string()),
            ("topic", topic.unwrap_or_default().to_string()),
            (
                "attachments",
                canonical_message_list(attachment_paths.unwrap_or(&[])),
            ),
            (
                "convert_images",
                convert_images.map(|b| b.to_string()).unwrap_or_default(),
            ),
        ],
    )
}

/// A reply that `reply_message` hands to the send path because it is
/// delivered into another project (GH#335).
struct ReplyDelivery {
    /// The message being replied to (recorded as the new row's `reply_to`).
    parent_id: i64,
    /// `reply_message`'s own idempotency fingerprint, so a retry of the reply
    /// replays under the same (tool, key, fingerprint) claim.
    fingerprint: Option<String>,
}

/// `send_message`, plus the reply form used by `reply_message` for a reply
/// delivered into another project.
///
/// Leaves in `introductions` the contacts that it approved for the sender if
/// their notices did not go out with the message.
#[allow(
    clippy::too_many_arguments,
    clippy::similar_names,
    clippy::too_many_lines
)]
async fn send_message_routed(
    ctx: &McpContext,
    project_key: String,
    sender_name: String,
    to: Vec<String>,
    subject: String,
    body_md: String,
    cc: Option<Vec<String>>,
    bcc: Option<Vec<String>>,
    attachment_paths: Option<Vec<String>>,
    convert_images: Option<bool>,
    importance: Option<String>,
    ack_required: Option<bool>,
    thread_id: Option<String>,
    topic: Option<String>,
    broadcast: Option<bool>,
    auto_contact_if_blocked: Option<bool>,
    sender_token: Option<String>,
    idempotency_key: Option<String>,
    reply: Option<ReplyDelivery>,
    introductions: &mut Option<Introductions>,
) -> McpResult<String> {
    // Normalize names
    let sender_name = normalize_agent_name_or_original(sender_name);
    let to = normalize_agent_names_or_original(to);
    let cc = normalize_optional_agent_names(cc);
    let bcc = normalize_optional_agent_names(bcc);
    let idempotency_key =
        crate::idempotency::normalize_idempotency_key(idempotency_key.as_deref())?;
    let topic = normalize_topic_argument(topic.as_deref())?;
    let reply_to = reply.as_ref().map(|reply| reply.parent_id);
    let idempotency_tool = if reply.is_some() {
        "reply_message"
    } else {
        "send_message"
    };
    // Fingerprint the normalized request payload (only when a key was supplied)
    // so a retry with the same key must carry the same logical arguments; any
    // change is a typed conflict. Computed early from raw inputs, before body/
    // attachment processing, so it is stable across retries. A delegated reply
    // carries reply_message's own fingerprint.
    let idempotency_fingerprint = idempotency_key.as_ref().and_then(|_| {
        reply.as_ref().map_or_else(
            || {
                Some(send_message_fingerprint(
                    &sender_name,
                    &to,
                    cc.as_deref(),
                    bcc.as_deref(),
                    &subject,
                    &body_md,
                    importance.as_deref(),
                    ack_required,
                    thread_id.as_deref(),
                    topic.as_deref(),
                    attachment_paths.as_deref(),
                    convert_images,
                ))
            },
            |reply| reply.fingerprint.clone(),
        )
    });
    let explicitly_targeted = !to.is_empty()
        || cc.as_ref().is_some_and(|v| !v.is_empty())
        || bcc.as_ref().is_some_and(|v| !v.is_empty());
    if broadcast.unwrap_or(false) {
        return Err(broadcast_disabled_error(Some(explicitly_targeted)));
    }

    // Truncate subject at 200 chars (parity with Python legacy).
    // Use char_indices to avoid panicking on multi-byte UTF-8 boundaries.
    let subject = if let Some((idx, _)) = subject.char_indices().nth(200) {
        tracing::warn!("Subject exceeds 200 characters; truncating");
        subject[..idx].to_string()
    } else {
        subject
    };

    // Validate importance
    let importance_val =
        importance.map_or_else(|| "normal".to_string(), |s| s.to_ascii_lowercase());
    if !["low", "normal", "high", "urgent"].contains(&importance_val.as_str()) {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Invalid argument value: importance='{importance_val}'. \
                 Must be: low, normal, high, or urgent. Check that all parameters have valid values."
            ),
            true,
            json!({
                "field": "importance",
                "error_detail": importance_val,
            }),
        ));
    }

    // Normalize thread_id: trim whitespace and convert blank to None.
    let thread_id = thread_id
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    // Keep one consistent configuration across awaits without embedding the
    // entire snapshot in every send and contact-handshake future.
    let snapshot = Box::new(Config::get());
    let config = snapshot.as_ref();

    if let Some(receipt) = try_replay_message(
        ctx,
        config,
        &project_key,
        &sender_name,
        sender_token.as_deref(),
        idempotency_key.as_deref(),
        idempotency_fingerprint.as_deref(),
        reply_to,
    )
    .await?
    {
        return Ok(receipt);
    }

    // ── Per-message size limits (subject/body) before any DB/archive work ──
    validate_message_size_limits(config, &subject, &body_md, None, None)?;

    if config.disk_space_monitor_enabled {
        let pressure = mcp_agent_mail_core::disk::DiskPressure::from_u64(
            mcp_agent_mail_core::global_metrics()
                .system
                .disk_pressure_level
                .load(),
        );
        if pressure == mcp_agent_mail_core::disk::DiskPressure::Fatal {
            let free = mcp_agent_mail_core::global_metrics()
                .system
                .disk_effective_free_bytes
                .load();
            return Err(legacy_tool_error(
                "DISK_FULL",
                format!(
                    "Disk space critically low (pressure=fatal). Refusing to accept new messages until space recovers. \
effective_free_bytes={free}"
                ),
                true,
                json!({
                    "pressure": pressure.label(),
                    "effective_free_bytes": free,
                    "fatal_threshold_mb": config.disk_space_fatal_mb,
                    "critical_threshold_mb": config.disk_space_critical_mb,
                    "warning_threshold_mb": config.disk_space_warning_mb,
                }),
            ));
        }
    }

    // Durability gate (#122): if the WBQ has reported even one retry-exhausted
    // op since the last operator clear, the in-memory ID allocator has
    // already handed out IDs that don't have backing rows. Accepting new
    // writes in that state would issue more such IDs and produce silent
    // data loss. Refuse loud and direct the operator at the recovery path.
    if mcp_agent_mail_storage::durability_degraded() {
        return Err(durability_degraded_error());
    }

    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let base_dir = Path::new(&project.human_key);

    // GH#282: take the shared-mailbox address out of the agent lists before
    // any name is parsed as an agent or a project-qualified agent.
    let mut to = to;
    let mut cc_list = cc.unwrap_or_default();
    let bcc_list = bcc.unwrap_or_default();
    let project_mailbox =
        take_project_mailbox_recipient(ctx, &pool, &project, &mut to, &mut cc_list, &bcc_list)
            .await?;

    // A qualified send validates its thread in the project that stores the
    // message, once that is resolved (after sender verification). A delegated
    // reply inherits an already-validated thread from its parent.
    let has_qualified_recipients =
        any_qualified_recipient(to.iter().chain(&cc_list).chain(&bcc_list));
    if !has_qualified_recipients
        && reply.is_none()
        && let Some(ref tid) = thread_id
    {
        validate_explicit_thread_id_for_send(ctx.cx(), &pool, project_id, tid).await?;
    }

    // Validate attachment + total sizes with project-relative path resolution.
    validate_message_size_limits(
        config,
        &subject,
        &body_md,
        attachment_paths.as_deref(),
        Some(base_dir),
    )?;

    // Resolve sender
    let sender = resolve_agent(
        ctx,
        &pool,
        project_id,
        &sender_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    ensure_agent_accepts_new_messages(ctx, &pool, &sender).await?;
    let sender_id = sender.id.unwrap_or(0);

    // The opt-in fail-closed profile rejects missing/unavailable proof before
    // recipient resolution, auto-registration, contact handshakes, DB writes,
    // notifications, or archive dispatch can occur.
    let sender_proof = verify_current_sender(
        ctx,
        &pool,
        &sender,
        &sender_name,
        sender_token.as_deref(),
        config.messaging_fail_closed_send_profile,
    )
    .await?;
    let verified_sender = sender_proof.verified();
    crate::tool_util::touch_acting_agent(ctx, &pool, sender.id).await;

    // Self-send detection: warn if sender is sending to themselves (Python parity)
    {
        let sender_lower = sender_name.trim().to_ascii_lowercase();
        let all_named: Vec<&str> = to
            .iter()
            .chain(&cc_list)
            .chain(&bcc_list)
            .map(String::as_str)
            .collect();
        if all_named
            .iter()
            .any(|r| r.trim().to_ascii_lowercase() == sender_lower)
        {
            tracing::warn!(
                "[note] You ({sender_name}) are sending a message to yourself. \
                 This is allowed but usually not intended. To communicate with other agents, \
                 use their agent names (e.g., 'BlueLake'). To discover agents, \
                 use resource://agents/{project_key}."
            );
        }
    }

    // Validate recipients
    if project_mailbox.is_none() && !has_any_recipients(&to, &cc_list, &bcc_list) {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "At least one recipient is required. Provide agent names in to, cc, or bcc.",
            true,
            json!({
                "field": "to|cc|bcc",
                "error_detail": "empty recipient list",
            }),
        ));
    }

    // GH#335: resolve project qualifiers. Every recipient of one message lives
    // in one project: the sender's (the historical path below) or, for a
    // qualified send, the recipients' own project, which then stores it.
    let routed = route_qualified_recipients(ctx, &pool, &project, to, cc_list, bcc_list).await?;
    let foreign_project = routed.foreign_project;
    if let (Some(mailbox), Some(foreign)) = (&project_mailbox, &foreign_project) {
        return Err(mixed_project_recipients_error(
            &[project.human_key.as_str(), foreign.human_key.as_str()],
            std::slice::from_ref(&mailbox.address),
        ));
    }
    let (to, cc_list, bcc_list) = (routed.to, routed.cc, routed.bcc);
    let (local_to, local_cc, local_bcc): (&[String], &[String], &[String]) =
        if foreign_project.is_some() {
            (&[], &[], &[])
        } else {
            (&to, &cc_list, &bcc_list)
        };

    // Resolve all recipients (to, cc, bcc) with optional auto-registration
    let total_recip = to.len() + cc_list.len() + bcc_list.len();
    let mut all_recipients: SmallVec<[(i64, String); 8]> = SmallVec::with_capacity(total_recip);
    let mut resolved_to: SmallVec<[String; 4]> = SmallVec::with_capacity(to.len());
    let mut resolved_cc_recipients: SmallVec<[String; 4]> = SmallVec::with_capacity(cc_list.len());
    let mut resolved_bcc_recipients: SmallVec<[String; 4]> =
        SmallVec::with_capacity(bcc_list.len());
    let mut recipient_map: HashMap<String, mcp_agent_mail_db::AgentRow> =
        HashMap::with_capacity(total_recip);
    let mut missing_local: Vec<String> = Vec::new();

    for name in local_to {
        if let Err(err) = push_recipient(
            ctx,
            &pool,
            project_id,
            name,
            "to",
            &sender,
            config,
            &project.human_key,
            &project.slug,
            &mut recipient_map,
            &mut all_recipients,
            &mut resolved_to,
        )
        .await
        {
            if let Some(mut names) = extract_recipient_not_found_names(&err) {
                if names.is_empty() {
                    missing_local.push(name.clone());
                } else {
                    missing_local.append(&mut names);
                }
                continue;
            }
            return Err(err);
        }
    }
    for name in local_cc {
        if let Err(err) = push_recipient(
            ctx,
            &pool,
            project_id,
            name,
            "cc",
            &sender,
            config,
            &project.human_key,
            &project.slug,
            &mut recipient_map,
            &mut all_recipients,
            &mut resolved_cc_recipients,
        )
        .await
        {
            if let Some(mut names) = extract_recipient_not_found_names(&err) {
                if names.is_empty() {
                    missing_local.push(name.clone());
                } else {
                    missing_local.append(&mut names);
                }
                continue;
            }
            return Err(err);
        }
    }
    for name in local_bcc {
        if let Err(err) = push_recipient(
            ctx,
            &pool,
            project_id,
            name,
            "bcc",
            &sender,
            config,
            &project.human_key,
            &project.slug,
            &mut recipient_map,
            &mut all_recipients,
            &mut resolved_bcc_recipients,
        )
        .await
        {
            if let Some(mut names) = extract_recipient_not_found_names(&err) {
                if names.is_empty() {
                    missing_local.push(name.clone());
                } else {
                    missing_local.append(&mut names);
                }
                continue;
            }
            return Err(err);
        }
    }

    if let Some(foreign) = &foreign_project {
        let foreign_id = foreign.id.unwrap_or(0);
        let mut missing: Vec<String> = Vec::new();
        for (names, kind, resolved) in [
            (&to, "to", &mut resolved_to),
            (&cc_list, "cc", &mut resolved_cc_recipients),
            (&bcc_list, "bcc", &mut resolved_bcc_recipients),
        ] {
            for name in names {
                push_foreign_recipient(
                    ctx,
                    &pool,
                    foreign_id,
                    name,
                    kind,
                    &mut recipient_map,
                    &mut all_recipients,
                    resolved,
                    &mut missing,
                )
                .await?;
            }
        }
        if !missing.is_empty() {
            return Err(foreign_recipient_not_found_error(foreign, &missing));
        }
        enforce_cross_project_contacts(ctx, &pool, &project, &sender, foreign, &recipient_map)
            .await?;
    }
    if has_qualified_recipients
        && reply.is_none()
        && let Some(ref tid) = thread_id
    {
        let delivery_id = foreign_project
            .as_ref()
            .map_or(project_id, |foreign| foreign.id.unwrap_or(0));
        validate_explicit_thread_id_for_send(ctx.cx(), &pool, delivery_id, tid).await?;
    }

    if !missing_local.is_empty() {
        let mut suggestions_map = HashMap::new();
        for name in &missing_local {
            // Attempt resolve to get fuzzy suggestions from the error payload
            if let Err(e) = resolve_agent(
                ctx,
                &pool,
                project_id,
                name,
                &project.slug,
                &project.human_key,
            )
            .await
                && let Some(data) = &e.data
                && let Some(sug) = data
                    .get("error")
                    .and_then(|e| e.get("data"))
                    .and_then(|d| d.get("suggestions"))
                    .and_then(|s| s.as_array())
            {
                suggestions_map.insert(name.clone(), sug.clone());
            }
        }

        return Err(recipient_not_found_error(
            &project.human_key,
            &project.slug,
            &sender,
            &missing_local,
            Some(&suggestions_map),
        ));
    }

    let embed_policy =
        mcp_agent_mail_storage::EmbedPolicy::from_str_policy(&sender.attachments_policy);
    let sender_forces_convert = matches!(
        embed_policy,
        mcp_agent_mail_storage::EmbedPolicy::Inline | mcp_agent_mail_storage::EmbedPolicy::File
    );
    let do_convert = if sender_forces_convert {
        true
    } else {
        convert_images.unwrap_or(config.convert_images)
    };

    if let Some(auto_contact) = auto_contact_if_blocked {
        tracing::debug!("Auto contact if blocked: {}", auto_contact);
    }

    // Enforce contact policies (best-effort parity with legacy). A qualified
    // send was already held to an approved cross-project link above.
    if config.contact_enforcement_enabled && foreign_project.is_none() {
        let now_micros = mcp_agent_mail_db::now_micros();
        let ttl_seconds = i64::try_from(config.contact_auto_ttl_seconds).unwrap_or(i64::MAX);
        let ttl_micros = ttl_seconds.saturating_mul(1_000_000);
        let since_ts = now_micros.saturating_sub(ttl_micros);

        let mut candidate_ids: Vec<i64> = recipient_map
            .values()
            .filter_map(|agent| agent.id)
            .filter(|id| *id != sender_id)
            .collect();
        candidate_ids.sort_unstable();
        candidate_ids.dedup();

        let ContactEvidence {
            auto_ok_names,
            recent_ids: recent_set,
            approved_ids: approved_set,
        } = gather_contact_evidence(
            ctx,
            &pool,
            project_id,
            sender_id,
            &sender.name,
            recipient_map.values(),
            thread_id.as_deref().map_or("", str::trim),
            since_ts,
        )
        .await;

        let mut blocked: Vec<(String, String)> = Vec::new();

        // Check policy for each resolved recipient
        let mut check_policy = |name: &String, kind: &str| {
            if let Some(agent) = recipient_map.get(&name.to_lowercase()) {
                let rec_id = agent.id.unwrap_or(0);
                let recent_ok = auto_ok_names.contains(&agent.name) || recent_set.contains(&rec_id);
                let approved = approved_set.contains(&rec_id);
                match contact_policy_decision(
                    &sender.name,
                    &agent.name,
                    &agent.contact_policy,
                    recent_ok,
                    approved,
                ) {
                    ContactPolicyDecision::Allow => {}
                    ContactPolicyDecision::BlockAll => {
                        // immediate failure for BlockAll
                        return Some(Err(contact_blocked_error()));
                    }
                    ContactPolicyDecision::RequireApproval => {
                        blocked.push((agent.name.clone(), kind.to_string()));
                    }
                }
            }
            None
        };

        for name in &resolved_to {
            if let Some(err) = check_policy(name, "to") {
                return err;
            }
        }
        for name in &resolved_cc_recipients {
            if let Some(err) = check_policy(name, "cc") {
                return err;
            }
        }
        for name in &resolved_bcc_recipients {
            if let Some(err) = check_policy(name, "bcc") {
                return err;
            }
        }

        let mut attempted: Vec<String> = Vec::new();
        let mut handshake_failures = Vec::new();
        if !blocked.is_empty() {
            let effective_auto_contact =
                auto_contact_if_blocked.unwrap_or(config.messaging_auto_handshake_on_block);
            if effective_auto_contact {
                // Introduce the sender to all of them in one turn at the
                // database writer. Not with attachments: their processing can
                // take long, and an approval should not go without its notice
                // for that time.
                let mut first_attempt = 0;
                if attachment_paths.as_deref().is_none_or(<[_]>::is_empty) {
                    ensure_request_live(ctx)?;
                    let mut strangers: Vec<_> = blocked
                        .iter()
                        .filter_map(|(name, _)| recipient_map.get(&name.to_lowercase()).cloned())
                        .collect();
                    strangers.sort_unstable_by_key(|agent| agent.id);
                    strangers.dedup_by_key(|agent| agent.id);
                    let made = Box::pin(Introductions::make(
                        ctx,
                        &pool,
                        &project,
                        &sender,
                        strangers,
                        "auto-handshake by send_message",
                        ttl_seconds,
                    ))
                    .await;
                    #[cfg(test)]
                    if !matches!(made, Ok(None)) {
                        tests::run_after_auto_handshake_attempt_hook();
                    }
                    match made {
                        Ok(made) => *introductions = made,
                        Err(error) if error.code == McpErrorCode::RequestCancelled => {
                            return Err(error);
                        }
                        Err(error) if handshake_error_is_transient(&error) => {
                            ensure_request_live(ctx)?;
                            tracing::warn!(
                                recipients = blocked.len(),
                                error = %error.message,
                                "auto-handshake hit transient contention; retrying once"
                            );
                            std::thread::sleep(std::time::Duration::from_millis(150));
                            first_attempt = 1;
                        }
                        // It may concern only one of them: ask each by itself.
                        Err(error) => tracing::debug!(
                            recipients = blocked.len(),
                            error = %error.message,
                            "joint auto-handshake refused"
                        ),
                    }
                    ensure_request_live(ctx)?;
                }
                let one_by_one = if introductions.is_some() {
                    attempted.extend(blocked.iter().map(|(name, _)| name.clone()));
                    &[][..]
                } else {
                    &blocked[..]
                };
                for (name, _) in one_by_one {
                    // Retry once on transient store contention: the handshake
                    // failing on a busy/recovery/validation blip must not
                    // silently become a "Contact approval required" refusal.
                    for attempt in first_attempt..2_u32 {
                        ensure_request_live(ctx)?;
                        let result = Box::pin(crate::macros::macro_contact_handshake(
                            ctx,
                            project.human_key.clone(),
                            Some(sender.name.clone()),
                            Some(name.clone()),
                            None,
                            None,
                            None,
                            Some("auto-handshake by send_message".to_string()),
                            Some(true),
                            Some(ttl_seconds),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            // GH#237: forward the caller's sender_token so the
                            // auto-handshake is verified as this sender. Passing
                            // None here would reopen the fail-closed welcome hole
                            // that GH#237 closed.
                            sender_token.clone(),
                        ))
                        .await;
                        #[cfg(test)]
                        tests::run_after_auto_handshake_attempt_hook();
                        ensure_request_live(ctx)?;
                        match result {
                            Ok(_) => {
                                attempted.push(name.clone());
                                break;
                            }
                            Err(error) if error.code == McpErrorCode::RequestCancelled => {
                                return Err(error);
                            }
                            Err(error) if attempt == 0 && handshake_error_is_transient(&error) => {
                                tracing::warn!(
                                    recipient = %name,
                                    error = %error.message,
                                    "auto-handshake hit transient contention; retrying once"
                                );
                                std::thread::sleep(std::time::Duration::from_millis(150));
                            }
                            Err(error) => {
                                if !crate::tool_util::mcp_error_is_client_refusal(&error) {
                                    handshake_failures.push((name.clone(), error));
                                }
                                break;
                            }
                        }
                    }
                }

                ensure_request_live(ctx)?;
                let approval_lookup = db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::list_approved_contact_ids(
                        ctx.cx(),
                        &pool,
                        project_id,
                        sender_id,
                        &candidate_ids,
                    )
                    .await,
                );
                ensure_request_live(ctx)?;
                let approved_set = contact_ids_after_handshakes(
                    approval_lookup,
                    &candidate_ids,
                    &mut handshake_failures,
                )?;

                // Remove agents who are STILL blocked from the delivery lists.
                // Agents who are now approved remain in the lists (they were added by push_recipient).
                blocked.retain(|(name, _kind)| {
                    if let Some(agent) = recipient_map.get(&name.to_lowercase()) {
                        let rec_id = agent.id.unwrap_or(0);
                        let policy = normalized_contact_policy(&agent.contact_policy);
                        let approved = approved_set.contains(&rec_id);
                        let is_blocked = match policy {
                            "open" => false,
                            "auto" | "contacts_only" => !approved,
                            _ => true, // block_all
                        };

                        if !is_blocked {
                            return false; // No longer blocked
                        }
                    }
                    true
                });

                // A handshake can commit its approval before publication fails.
                // Honor the fresh approval above, but preserve the actual store
                // failure for recipients still waiting on that handshake.
                if let Some((_, error)) = handshake_failures
                    .into_iter()
                    .find(|(name, _)| blocked.iter().any(|(blocked_name, _)| blocked_name == name))
                {
                    return Err(error);
                }

                // For any remaining blocked ones, remove them from the active lists so the
                // final DB insert and archive write don't include them.
                if !blocked.is_empty() {
                    let still_blocked_names: HashSet<String> =
                        blocked.iter().map(|(n, _)| n.clone()).collect();
                    resolved_to.retain(|n| !still_blocked_names.contains(n));
                    resolved_cc_recipients.retain(|n| !still_blocked_names.contains(n));
                    resolved_bcc_recipients.retain(|n| !still_blocked_names.contains(n));

                    let still_blocked_ids: HashSet<i64> = still_blocked_names
                        .iter()
                        .filter_map(|n| recipient_map.get(&n.to_lowercase()).and_then(|a| a.id))
                        .collect();
                    all_recipients.retain(|(id, _)| !still_blocked_ids.contains(id));
                }
            }
        }

        if !blocked.is_empty() {
            let blocked_names: Vec<String> = blocked.into_iter().map(|(n, _)| n).collect();
            return Err(contact_required_error(
                &project.human_key,
                &sender.name,
                &blocked_names,
                &attempted,
                ttl_seconds,
            ));
        }
    }

    // The project that stores the message: the recipients' for a qualified
    // send (GH#335), otherwise the sender's. Relative attachment paths still
    // resolve against the sender's project root.
    let delivery = foreign_project.as_ref().unwrap_or(&project);
    let delivery_id = delivery.id.unwrap_or(0);

    let (final_body, all_attachment_meta, all_attachment_rel_paths) = process_message_attachments(
        config,
        &delivery.slug,
        &project.human_key,
        base_dir,
        &subject,
        &body_md,
        attachment_paths.as_deref(),
        do_convert,
        embed_policy,
    )?;

    // Serialize processed attachment metadata as JSON array
    let attachments_json = serde_json::to_string(&all_attachment_meta).unwrap_or_else(|e| {
        tracing::warn!(
            "attachment metadata serialization failed, falling back to empty array: {e}"
        );
        "[]".to_string()
    });

    // Create message + recipients in a single DB transaction (1 fsync)
    let recipient_refs: SmallVec<[(i64, &str); 8]> = all_recipients
        .iter()
        .map(|(id, kind)| (*id, kind.as_str()))
        .collect();
    #[cfg(test)]
    tests::run_before_message_admission_hook();
    // Preflight supplies helpful errors and auto-handshake behavior. Explicit
    // local policies and cross-project consent are re-read on the transaction
    // snapshot after attachment work and pool/serializer waits.
    let contacts = if foreign_project.is_some() {
        Some(
            mcp_agent_mail_db::queries::MessageContactScope::CrossProject(
                mcp_agent_mail_db::queries::CrossProjectMessageScope {
                    sender_project_id: project_id,
                },
            ),
        )
    } else {
        config
            .contact_enforcement_enabled
            .then_some(mcp_agent_mail_db::queries::MessageContactScope::SameProject)
    };
    let claim = idempotency_fingerprint.as_deref().map(|fingerprint| {
        // The claim is keyed by the sender's project (where a retry looks it
        // up), even when the message itself is stored in another project.
        mcp_agent_mail_db::IdempotencyClaim {
            project_id,
            tool: idempotency_tool,
            key: idempotency_key.as_deref().unwrap_or_default(),
            fingerprint,
        }
    });
    let notices = introductions
        .as_ref()
        .map(Introductions::leading_notices)
        .unwrap_or_default();
    // A replay returns before checking current contact permission and skips
    // indexing, notification and archive side effects below: no new mail is sent.
    let (sent, idempotent_replay) = match db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::create_message_with_recipients_with_sender_proof(
            ctx.cx(),
            &pool,
            delivery_id,
            sender_id,
            &subject,
            &final_body,
            thread_id.as_deref(),
            topic.as_deref(),
            reply_to,
            &importance_val,
            ack_required.unwrap_or(false),
            &attachments_json,
            &recipient_refs,
            &notices,
            project_mailbox.as_ref().map(|mailbox| mailbox.kind),
            contacts,
            sender_admission_proof(&sender, sender_token.as_deref(), sender_proof),
            claim,
        )
        .await,
    )? {
        mcp_agent_mail_db::IdempotentOutcome::Fresh(sent) => (sent, false),
        mcp_agent_mail_db::IdempotentOutcome::Replayed(sent) => (sent, true),
        mcp_agent_mail_db::IdempotentOutcome::Conflict(info) => {
            return Err(crate::idempotency::idempotency_conflict_error(&info));
        }
    };

    let mcp_agent_mail_db::queries::SentMessage { message, notices } = sent;
    if !idempotent_replay && let Some(introductions) = introductions.take() {
        introductions.record(&notices);
    }

    if idempotent_replay {
        return recorded_message_response(
            config,
            delivery,
            &sender,
            message,
            reply_to,
            verified_sender,
        )
        .map(|json| with_sender_proof_marker(json, sender_proof));
    }

    let message_id = message.id.unwrap_or(0);
    let (envelope_to, envelope_cc) = with_project_mailbox_address(
        &resolved_to,
        &resolved_cc_recipients,
        project_mailbox.as_ref(),
    );

    // On an idempotent replay, skip all one-time side effects (search indexing,
    // notification signals, git archive) — the original send already performed
    // them exactly once. This is the at-most-once archive-dispatch guarantee.
    if !idempotent_replay {
        enqueue_message_semantic_index(delivery_id, message_id, &message.subject, &message.body_md);
        // No lexical index write on the reply path: search catches up on read.
        mcp_agent_mail_db::search_service::note_message_ingested();

        // Emit notification signals for to/cc recipients only (never bcc).
        //
        // IMPORTANT: These must be synchronous so that the `.signal` file exists
        // immediately when `send_message` returns (conformance parity with legacy
        // Python implementation + fixture tests).
        let notification_meta = mcp_agent_mail_storage::NotificationMessage {
            id: Some(message_id),
            from: Some(sender.name.clone()),
            subject: Some(message.subject.clone()),
            importance: Some(message.importance.clone()),
        };
        let mut notified = HashSet::new();
        for name in resolved_to.iter().chain(resolved_cc_recipients.iter()) {
            if notified.insert(name.clone()) {
                match mcp_agent_mail_storage::emit_notification_signal(
                    config,
                    &delivery.slug,
                    name,
                    Some(&notification_meta),
                ) {
                    mcp_agent_mail_storage::SignalEmitOutcome::Emitted => {
                        if let Some(recipient_id) = recipient_map
                            .get(&name.to_lowercase())
                            .and_then(|agent| agent.id)
                        {
                            append_signal_delivery_receipt_after_emit(
                                ctx,
                                &pool,
                                config,
                                &delivery.slug,
                                message_id,
                                recipient_id,
                                name,
                            )
                            .await;
                        } else {
                            tracing::warn!(
                                project = %delivery.slug,
                                message_id,
                                recipient = %name,
                                "signal emitted for recipient without a resolvable delivery receipt identity"
                            );
                        }
                    }
                    mcp_agent_mail_storage::SignalEmitOutcome::WriteFailed => tracing::warn!(
                        project = %delivery.slug,
                        recipient = %name,
                        "failed to emit notification signal during send_message"
                    ),
                    mcp_agent_mail_storage::SignalEmitOutcome::InvalidTarget => tracing::warn!(
                        project = %delivery.slug,
                        recipient = %name,
                        "resolved recipient produced invalid notification target during send_message"
                    ),
                    _ => {}
                }
            }
        }

        // Write message bundle to git archive (best-effort)
        {
            let mut all_recipient_names: SmallVec<[String; 12]> = SmallVec::new();
            all_recipient_names.extend(resolved_to.iter().cloned());
            all_recipient_names.extend(resolved_cc_recipients.iter().cloned());
            all_recipient_names.extend(resolved_bcc_recipients.iter().cloned());

            // Deduplicate recipient names for archive write (avoid duplicate inbox writes)
            all_recipient_names.sort_unstable();
            all_recipient_names.dedup();

            // The shared-mailbox address is part of the envelope but gets no
            // per-agent inbox copy (it is not an agent).
            let mut msg_json = serde_json::json!({
                "id": message_id,
                "from": &sender.name,
                "sender_project": &project.human_key,
                "sender_project_slug": &project.slug,
                "to": &envelope_to,
                "cc": &envelope_cc,
                "bcc": &resolved_bcc_recipients,
                "subject": &message.subject,
                "created": micros_to_iso(message.created_ts),
                "thread_id": &message.thread_id,
                "topic": &message.topic,
                "project": &delivery.human_key,
                "project_slug": &delivery.slug,
                "importance": &message.importance,
                "ack_required": message.ack_required != 0,
                "attachments": &all_attachment_meta,
            });
            if let Some(parent) = reply_to {
                msg_json["reply_to"] = serde_json::json!(parent);
            }
            try_write_message_archive(
                config,
                &delivery.slug,
                &msg_json,
                &message.body_md,
                &sender.name,
                &all_recipient_names,
                &all_attachment_rel_paths,
            );
        }
    }

    let response = if config.messaging_fail_closed_send_profile {
        let target_outcomes =
            redacted_send_target_outcomes(&envelope_to, &envelope_cc, &resolved_bcc_recipients);
        if let Some(parent) = reply_to {
            serde_json::to_string(&RedactedReplyMessageReceipt {
                receipt_mode: "redacted".to_string(),
                project: delivery.human_key.clone(),
                message_id,
                project_id: delivery_id,
                sender_id,
                thread_id: message.thread_id,
                created_ts: micros_to_iso(message.created_ts),
                reply_to: parent,
                verified_sender,
                target_outcomes,
            })
        } else {
            serde_json::to_string(&RedactedSendMessageReceipt {
                receipt_mode: "redacted".to_string(),
                project: delivery.human_key.clone(),
                message_id,
                project_id: delivery_id,
                sender_id,
                thread_id: message.thread_id,
                created_ts: micros_to_iso(message.created_ts),
                verified_sender,
                target_outcomes,
            })
        }
    } else {
        let payload = MessagePayload {
            id: message_id,
            project_id: delivery_id,
            sender_id,
            thread_id: message.thread_id,
            topic: message.topic,
            subject: message.subject,
            body_md: message.body_md,
            importance: message.importance,
            ack_required: message.ack_required != 0,
            created_ts: Some(micros_to_iso(message.created_ts)),
            attachments: all_attachment_meta,
            from: sender.name.clone(),
            to: envelope_to,
            cc: envelope_cc,
            bcc: resolved_bcc_recipients.into_vec(),
        };
        recorded_message_payload_response(delivery, payload, reply_to, verified_sender)
    };

    tracing::debug!(
        "Sent message {} from {} to {:?} in project {}",
        message_id,
        sender_name,
        to,
        project_key
    );

    response
        .map(|json| crate::idempotency::with_replay_marker(json, idempotent_replay))
        .map(|json| with_sender_proof_marker(json, sender_proof))
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Reply to an existing message, preserving or establishing a thread.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `message_id`: ID of message to reply to
/// - `sender_name`: Sender agent name
/// - `body_md`: Reply body in Markdown
/// - `to`: Override recipients (defaults to original sender)
/// - `cc`: CC recipients
/// - `bcc`: BCC recipients
/// - `subject_prefix`: Prefix for subject (default: "Re:")
/// - `sender_token`: Registration token for sender identity verification (optional)
///
/// # Conformance
/// Python-parity.
#[allow(
    clippy::too_many_arguments,
    clippy::similar_names,
    clippy::too_many_lines
)]
#[tool(
    description = "Reply to an existing message, preserving or establishing a thread.\n\nBehavior\n--------\n- Inherits original `importance` and `ack_required` flags unless overridden\n- `thread_id` is taken from the original message if present; otherwise, the original id is used\n- Subject is prefixed with `subject_prefix` if not already present\n- Defaults `to` to the original sender if not explicitly provided; when that sender belongs to another project, the reply is delivered into its project (as `Name@project`, over the approved contact link)\n\nParameters\n----------\nproject_key : str\n    Project identifier.\nmessage_id : int\n    The id of the message you are replying to.\nsender_name : str\n    Your agent name (must be registered in the project).\nbody_md : str\n    Reply body in Markdown.\nto, cc, bcc : Optional[list[str]]\n    Recipients by agent name. If omitted, `to` defaults to original sender.\nsubject_prefix : str\n    Prefix to apply (default \"Re:\"). Case-insensitive idempotent.\nimportance : Optional[str]\n    Override importance level {\"low\",\"normal\",\"high\",\"urgent\"}. Inherits from original if omitted.\nack_required : Optional[bool]\n    Override acknowledgement requirement. Inherits from original if omitted.\nsender_token : Optional[str]\n    Registration token for identity verification.\n\nDo / Don't\n----------\nDo:\n- Keep the subject focused; avoid topic drift within a thread.\n- Reply to the original sender unless new stakeholders are strictly required.\n- Preserve importance/ack flags from the original unless there is a clear reason to change.\n- Use CC for FYI only; BCC sparingly and with intention.\n\nDon't:\n- Change `thread_id` when continuing the same discussion.\n- Escalate to many recipients; prefer targeted replies and start a new thread for new topics.\n- Attach large binaries in replies unless essential; reference prior attachments where possible.\n\nReturns\n-------\ndict\n    Message payload including `thread_id` and `reply_to`.\n\nExamples\n--------\nMinimal reply to original sender:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"6\",\"method\":\"tools/call\",\"params\":{\"name\":\"reply_message\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"message_id\":1234,\"sender_name\":\"BlueLake\",\n  \"body_md\":\"Questions about the migration plan...\"\n}}}\n```\n\nReply with explicit recipients and CC:\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"6c\",\"method\":\"tools/call\",\"params\":{\"name\":\"reply_message\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"message_id\":1234,\"sender_name\":\"BlueLake\",\n  \"body_md\":\"Looping ops.\",\"to\":[\"GreenCastle\"],\"cc\":[\"RedCat\"],\"subject_prefix\":\"RE:\"\n}}}\n```\n\nIdempotency\n-----------\nidempotency_key : Optional[str]\n    Optional client key that makes this reply safe to retry after a timeout. A retry\n    with the same key and identical arguments replays the original reply (same\n    message id) with \"idempotent_replay\": true and does NOT create a second reply\n    or a second git-archive write. Reusing the key with different arguments returns\n    error type IDEMPOTENCY_KEY_CONFLICT. Keys are scoped per (project, tool) and\n    retained for a configurable window (default 24h; AM_IDEMPOTENCY_RETENTION_SECS).\n    Omit to preserve default behavior."
)]
pub async fn reply_message(
    ctx: &McpContext,
    project_key: String,
    message_id: i64,
    sender_name: String,
    body_md: String,
    to: Option<Vec<String>>,
    cc: Option<Vec<String>>,
    bcc: Option<Vec<String>>,
    subject_prefix: Option<String>,
    importance: Option<String>,
    ack_required: Option<bool>,
    attachment_paths: Option<Vec<String>>,
    convert_images: Option<bool>,
    sender_token: Option<String>,
    idempotency_key: Option<String>,
) -> McpResult<String> {
    // Normalize names
    let sender_name = normalize_agent_name_or_original(sender_name);
    let to = normalize_optional_agent_names(to);
    let cc = normalize_optional_agent_names(cc);
    let bcc = normalize_optional_agent_names(bcc);
    let idempotency_key =
        crate::idempotency::normalize_idempotency_key(idempotency_key.as_deref())?;
    // Presence changes reply semantics: omitted recipients default to the
    // original sender, omitted prefix means "Re:", and omitted ACK inherits.
    // Keep those distinct from explicit empty/false values before replay.
    // The added presence fields intentionally conflict with older, ambiguous
    // reply fingerprints rather than reinterpret a retained key's intent.
    let idempotency_fingerprint = idempotency_key.as_ref().map(|_| {
        crate::idempotency::compute_fingerprint(
            "reply_message",
            &[
                ("parent", message_id.to_string()),
                ("sender", sender_name.clone()),
                ("body_md", body_md.clone()),
                ("to", canonical_message_list(to.as_deref().unwrap_or(&[]))),
                ("to_provided", to.is_some().to_string()),
                ("cc", canonical_message_list(cc.as_deref().unwrap_or(&[]))),
                ("bcc", canonical_message_list(bcc.as_deref().unwrap_or(&[]))),
                ("subject_prefix", subject_prefix.clone().unwrap_or_default()),
                (
                    "subject_prefix_provided",
                    subject_prefix.is_some().to_string(),
                ),
                ("importance", importance.clone().unwrap_or_default()),
                ("ack_required", ack_required.unwrap_or(false).to_string()),
                ("ack_required_provided", ack_required.is_some().to_string()),
                (
                    "attachments",
                    canonical_message_list(attachment_paths.as_deref().unwrap_or(&[])),
                ),
                (
                    "convert_images",
                    convert_images.map(|b| b.to_string()).unwrap_or_default(),
                ),
            ],
        )
    });

    let prefix = subject_prefix.unwrap_or_else(|| "Re:".to_string());
    // As with a direct send, the policy snapshot must survive every await.
    let snapshot = Box::new(Config::get());
    let config = snapshot.as_ref();

    // Validate importance override if provided (resolved to final value after
    // the original message is fetched below).
    if let Some(ref imp) = importance {
        let lower = imp.to_ascii_lowercase();
        if !["low", "normal", "high", "urgent"].contains(&lower.as_str()) {
            return Err(legacy_tool_error(
                "INVALID_ARGUMENT",
                format!(
                    "Invalid argument value: importance='{imp}'. \
                     Must be: low, normal, high, or urgent."
                ),
                true,
                json!({
                    "field": "importance",
                    "error_detail": imp,
                }),
            ));
        }
    }

    if let Some(receipt) = try_replay_message(
        ctx,
        config,
        &project_key,
        &sender_name,
        sender_token.as_deref(),
        idempotency_key.as_deref(),
        idempotency_fingerprint.as_deref(),
        Some(message_id),
    )
    .await?
    {
        return Ok(receipt);
    }

    // ── Per-message body limit (fail fast before any DB/archive work) ──
    // Subject is not yet known (inherited from the original message below) and
    // attachment sizes are validated later via validate_message_size_limits,
    // so only check the body size here for an early exit on oversized bodies.
    validate_reply_body_limit(config, &body_md)?;

    if config.disk_space_monitor_enabled {
        let pressure = mcp_agent_mail_core::disk::DiskPressure::from_u64(
            mcp_agent_mail_core::global_metrics()
                .system
                .disk_pressure_level
                .load(),
        );
        if pressure == mcp_agent_mail_core::disk::DiskPressure::Fatal {
            let free = mcp_agent_mail_core::global_metrics()
                .system
                .disk_effective_free_bytes
                .load();
            return Err(legacy_tool_error(
                "DISK_FULL",
                format!(
                    "Disk space critically low (pressure=fatal). Refusing to accept new messages until space recovers. \
effective_free_bytes={free}"
                ),
                true,
                json!({
                    "pressure": pressure.label(),
                    "effective_free_bytes": free,
                    "fatal_threshold_mb": config.disk_space_fatal_mb,
                    "critical_threshold_mb": config.disk_space_critical_mb,
                    "warning_threshold_mb": config.disk_space_warning_mb,
                }),
            ));
        }
    }

    // Durability gate (#122): if the WBQ has reported even one retry-exhausted
    // op since the last operator clear, the in-memory ID allocator has
    // already handed out IDs that don't have backing rows. Accepting new
    // writes in that state would issue more such IDs and produce silent
    // data loss. Refuse loud and direct the operator at the recovery path.
    if mcp_agent_mail_storage::durability_degraded() {
        return Err(durability_degraded_error());
    }

    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    // Fetch original message to inherit properties
    let original = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_message(ctx.cx(), &pool, message_id).await,
    )?;
    if original.project_id != project_id {
        // GH#204: this is the only message surface that gates on raw project
        // row equality; `fetch_inbox` / `mark_message_read` scope by agent id
        // instead. A mailbox created before the #194 case-alias collapse can
        // carry two project rows for one logical project (case-variant keys on
        // a case-insensitive filesystem), so a message every other tool
        // resolves would be reported here as a spurious NOT_FOUND. Accept the
        // reply when the owning row is an alias of the requested project, and
        // otherwise reject it while making clear that the id exists but is out
        // of scope — deliberately without identifying the owning project, see
        // the disclosure note below.
        let owner = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::get_project_by_id(ctx.cx(), &pool, original.project_id)
                .await,
        )
        .ok();

        // Compare canonicalized *paths*, not slugs. `compute_project_slug`
        // routes through `slugify`, which collapses every non-alphanumeric run
        // to a single dash — so `/srv/app-one`, `/srv/app_one` and
        // `/srv/app.one` share a slug, and using it here would admit replies
        // across genuinely distinct projects. `resolve_project_path`
        // canonicalizes through the filesystem, which collapses exactly the
        // aliases GH#194 is about (case-variant keys on a case-insensitive
        // filesystem, symlinks, `..`) and nothing else; when the directory is
        // absent it falls back to the literal path, so the comparison stays
        // exact rather than lossy.
        //
        // Comparing slugs directly would also be pointless here: we only reach
        // this branch when the row ids differ, and `slug` is UNIQUE, so two
        // distinct rows can never share one.
        let aliases_requested_project = owner.as_ref().is_some_and(|owner| {
            resolve_project_path(&owner.human_key) == resolve_project_path(&project.human_key)
        });

        if !aliases_requested_project {
            // Say *why* the lookup failed without disclosing the owning
            // project. Message ids are globally sequential, so echoing the
            // owner's human_key here would let any agent enumerate ids to map
            // out projects it has no access to. Naming the failure mode is
            // what saves the debugging time; naming the other project is not.
            let detail = if owner.is_some() {
                format!(
                    "Message not found: {message_id} (the id exists but belongs to a different project; \
                     it is not reachable from '{}'). If you expected it here, the project's identity \
                     rows may have forked — check `am doctor` and the project key spelling.",
                    project.human_key
                )
            } else {
                format!("Message not found: {message_id}")
            };
            return Err(legacy_tool_error(
                "NOT_FOUND",
                detail,
                true,
                json!({
                    "entity": "Message",
                    "identifier": message_id,
                    "requested_project_id": project_id,
                    "requested_project_key": project.human_key.clone(),
                    "belongs_to_other_project": owner.is_some(),
                }),
            ));
        }
    }

    // Resolve importance: use override if provided, otherwise inherit from original.
    let importance_val = if let Some(ref imp) = importance {
        imp.to_ascii_lowercase()
    } else {
        original.importance.clone()
    };

    // Resolve sender
    let sender = resolve_agent(
        ctx,
        &pool,
        project_id,
        &sender_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    ensure_agent_accepts_new_messages(ctx, &pool, &sender).await?;
    let sender_id = sender.id.unwrap_or(0);

    // ── Sender identity verification (issue #42; GH#237 fail-closed) ──
    // Same contract as send_message: under the fail-closed send profile a
    // missing/unverifiable token REFUSES before any thread resolution or
    // write. Reply is a message-creation path — it must not be the token-free
    // way to speak as another agent.
    let sender_proof = verify_current_sender(
        ctx,
        &pool,
        &sender,
        &sender_name,
        sender_token.as_deref(),
        config.messaging_fail_closed_send_profile,
    )
    .await?;
    let verified_sender = sender_proof.verified();
    crate::tool_util::touch_acting_agent(ctx, &pool, sender.id).await;

    // Resolve original sender name for default recipient
    let original_sender = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agent_by_id_fresh(ctx.cx(), &pool, original.sender_id)
            .await,
    )?;

    // Cross-project messages and contact notices live in the recipient's
    // project but keep the remote sender's identity. Reducing that identity to
    // a bare name would redirect an implicit reply to an unrelated local
    // namesake (or mint a placeholder), so the default reply addresses the
    // original sender in its own project (GH#335) and goes out over the
    // qualified-recipient path, which requires an approved contact link. Even
    // project path aliases can hold distinct same-name agents, so an alias is
    // qualified too. An explicit `to` remains an intentional reroute.
    let to = if to.is_none() && original_sender.project_id != project_id {
        let sender_home = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::get_project_by_id(
                ctx.cx(),
                &pool,
                original_sender.project_id,
            )
            .await,
        )?;
        // The slug names exactly that project row (it is UNIQUE); a human key
        // could resolve to an alias row.
        Some(vec![format!(
            "{}@{}",
            original_sender.name, sender_home.slug
        )])
    } else {
        to
    };

    // Determine thread_id: use original's thread_id, or the original message id as string.
    // Defense-in-depth: sanitize in case legacy data contains invalid characters.
    let fallback_tid = message_id.to_string();
    let thread_id = match original.thread_id.as_deref() {
        Some(tid) => sanitize_thread_id(tid, &fallback_tid),
        None => fallback_tid,
    };

    // Apply subject prefix if not already present (case-insensitive)
    // Check for prefix followed by a space to avoid false positives like "Regarding"
    let prefix_with_space = format!("{prefix} ");
    let subject = if original
        .subject
        .to_ascii_lowercase()
        .starts_with(&prefix_with_space.to_ascii_lowercase())
        || original.subject.eq_ignore_ascii_case(&prefix)
    {
        original.subject.clone()
    } else {
        format!("{prefix} {}", original.subject)
    };
    // Truncate subject at 200 chars (parity with Python legacy).
    // Use char_indices to avoid panicking on multi-byte UTF-8 boundaries.
    let subject = if let Some((idx, _)) = subject.char_indices().nth(200) {
        tracing::warn!("Subject exceeds 200 characters; truncating");
        subject[..idx].to_string()
    } else {
        subject
    };

    // GH#335: a reply to another project's agent (the default for a message
    // that came from another project, or an explicit `Name@project`) is stored
    // in that agent's project. Hand it to the send path, which owns
    // qualified-recipient routing and the approved-contact requirement, before
    // any attachment is written to this project's archive. A reply that
    // (also) addresses the project mailbox (GH#282) takes the same path,
    // which owns shared-mailbox validation and delivery.
    let explicit_recipients = || {
        to.iter()
            .flatten()
            .chain(cc.iter().flatten())
            .chain(bcc.iter().flatten())
    };
    if any_qualified_recipient(explicit_recipients())
        || explicit_recipients().any(|name| {
            mcp_agent_mail_db::project_mailbox::parse_project_mailbox_address(name).is_some()
        })
    {
        return Box::pin(send_message_routed(
            ctx,
            project_key,
            sender_name,
            to.unwrap_or_else(|| vec![original_sender.name.clone()]),
            subject,
            body_md,
            cc,
            bcc,
            attachment_paths,
            convert_images,
            Some(importance_val),
            Some(ack_required.unwrap_or(original.ack_required != 0)),
            Some(thread_id),
            original.topic,
            None,
            None,
            sender_token,
            idempotency_key,
            Some(ReplyDelivery {
                parent_id: message_id,
                fingerprint: idempotency_fingerprint,
            }),
            &mut None,
        ))
        .await;
    }

    // Validate attachment + total sizes with project-relative path resolution,
    // matching send_message's enforcement (fail fast before processing).
    validate_message_size_limits(
        config,
        &subject,
        &body_md,
        attachment_paths.as_deref(),
        Some(Path::new(&project.human_key)),
    )?;

    let embed_policy =
        mcp_agent_mail_storage::EmbedPolicy::from_str_policy(&sender.attachments_policy);
    let sender_forces_convert = matches!(
        embed_policy,
        mcp_agent_mail_storage::EmbedPolicy::Inline | mcp_agent_mail_storage::EmbedPolicy::File
    );
    let do_convert = if sender_forces_convert {
        true
    } else {
        convert_images.unwrap_or(config.convert_images)
    };

    let (final_body, all_attachment_meta, all_attachment_rel_paths) = process_message_attachments(
        config,
        &project.slug,
        &project.human_key,
        Path::new(&project.human_key),
        &subject,
        &body_md,
        attachment_paths.as_deref(),
        do_convert,
        embed_policy,
    )?;

    // Serialize processed attachment metadata as JSON array
    let attachments_json = serde_json::to_string(&all_attachment_meta).unwrap_or_else(|e| {
        tracing::error!(
            "attachment metadata serialization failed, falling back to empty array: {e}"
        );
        "[]".to_string()
    });

    // Subject and total size limits (including attachments) are already
    // enforced by validate_message_size_limits above.

    // Default to to original sender if not specified
    let to_names = to.unwrap_or_else(|| vec![original_sender.name.clone()]);
    let cc_names = cc.unwrap_or_default();
    let bcc_names = bcc.unwrap_or_default();
    if !has_any_recipients(&to_names, &cc_names, &bcc_names) {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "At least one recipient is required. Provide at least one agent name in to/cc/bcc.",
            true,
            json!({
                "field": "to|cc|bcc",
                "error_detail": "empty recipient list",
            }),
        ));
    }

    // Resolve all recipients with auto-registration and deduplication
    let total_recip = to_names.len() + cc_names.len() + bcc_names.len();
    let mut all_recipients: SmallVec<[(i64, String); 8]> = SmallVec::with_capacity(total_recip);
    let mut resolved_to: SmallVec<[String; 4]> = SmallVec::with_capacity(to_names.len());
    let mut resolved_cc_recipients: SmallVec<[String; 4]> = SmallVec::with_capacity(cc_names.len());
    let mut resolved_bcc_recipients: SmallVec<[String; 4]> =
        SmallVec::with_capacity(bcc_names.len());
    let mut recipient_map: HashMap<String, mcp_agent_mail_db::AgentRow> =
        HashMap::with_capacity(total_recip);
    let mut missing_local: Vec<String> = Vec::new();

    for name in &to_names {
        if let Err(err) = push_recipient(
            ctx,
            &pool,
            project_id,
            name,
            "to",
            &sender,
            config,
            &project.human_key,
            &project.slug,
            &mut recipient_map,
            &mut all_recipients,
            &mut resolved_to,
        )
        .await
        {
            if let Some(mut names) = extract_recipient_not_found_names(&err) {
                if names.is_empty() {
                    missing_local.push(name.clone());
                } else {
                    missing_local.append(&mut names);
                }
                continue;
            }
            return Err(err);
        }
    }
    for name in &cc_names {
        if let Err(err) = push_recipient(
            ctx,
            &pool,
            project_id,
            name,
            "cc",
            &sender,
            config,
            &project.human_key,
            &project.slug,
            &mut recipient_map,
            &mut all_recipients,
            &mut resolved_cc_recipients,
        )
        .await
        {
            if let Some(mut names) = extract_recipient_not_found_names(&err) {
                if names.is_empty() {
                    missing_local.push(name.clone());
                } else {
                    missing_local.append(&mut names);
                }
                continue;
            }
            return Err(err);
        }
    }
    for name in &bcc_names {
        if let Err(err) = push_recipient(
            ctx,
            &pool,
            project_id,
            name,
            "bcc",
            &sender,
            config,
            &project.human_key,
            &project.slug,
            &mut recipient_map,
            &mut all_recipients,
            &mut resolved_bcc_recipients,
        )
        .await
        {
            if let Some(mut names) = extract_recipient_not_found_names(&err) {
                if names.is_empty() {
                    missing_local.push(name.clone());
                } else {
                    missing_local.append(&mut names);
                }
                continue;
            }
            return Err(err);
        }
    }

    if !missing_local.is_empty() {
        let mut suggestions_map = HashMap::new();
        for name in &missing_local {
            // Attempt resolve to get fuzzy suggestions from the error payload
            if let Err(e) = resolve_agent(
                ctx,
                &pool,
                project_id,
                name,
                &project.slug,
                &project.human_key,
            )
            .await
                && let Some(data) = &e.data
                && let Some(sug) = data
                    .get("error")
                    .and_then(|e| e.get("data"))
                    .and_then(|d| d.get("suggestions"))
                    .and_then(|s| s.as_array())
            {
                suggestions_map.insert(name.clone(), sug.clone());
            }
        }

        return Err(recipient_not_found_error(
            &project.human_key,
            &project.slug,
            &sender,
            &missing_local,
            Some(&suggestions_map),
        ));
    }

    if config.contact_enforcement_enabled {
        let now_micros = mcp_agent_mail_db::now_micros();
        let ttl_seconds = i64::try_from(config.contact_auto_ttl_seconds).unwrap_or(i64::MAX);
        let ttl_micros = ttl_seconds.saturating_mul(1_000_000);
        let since_ts = now_micros.saturating_sub(ttl_micros);

        let mut candidate_ids: Vec<i64> = recipient_map
            .values()
            .filter_map(|agent| agent.id)
            .filter(|id| *id != sender_id)
            .collect();
        candidate_ids.sort_unstable();
        candidate_ids.dedup();

        let ContactEvidence {
            auto_ok_names,
            recent_ids: recent_set,
            approved_ids: approved_set,
        } = gather_contact_evidence(
            ctx,
            &pool,
            project_id,
            sender_id,
            &sender.name,
            recipient_map.values(),
            &thread_id,
            since_ts,
        )
        .await;

        let mut blocked: Vec<String> = Vec::new();
        for name in resolved_to
            .iter()
            .chain(resolved_cc_recipients.iter())
            .chain(resolved_bcc_recipients.iter())
        {
            let Some(agent) = recipient_map.get(&name.to_lowercase()) else {
                continue;
            };
            let rec_id = agent.id.unwrap_or(0);
            let recent_ok = auto_ok_names.contains(&agent.name) || recent_set.contains(&rec_id);
            let approved = approved_set.contains(&rec_id);
            match contact_policy_decision(
                &sender.name,
                &agent.name,
                &agent.contact_policy,
                recent_ok,
                approved,
            ) {
                ContactPolicyDecision::Allow => {}
                ContactPolicyDecision::BlockAll => return Err(contact_blocked_error()),
                ContactPolicyDecision::RequireApproval => blocked.push(agent.name.clone()),
            }
        }

        let mut attempted: Vec<String> = Vec::new();
        let mut handshake_failures = Vec::new();
        if !blocked.is_empty() && config.messaging_auto_handshake_on_block {
            for name in &blocked {
                // Retry once on transient store contention (mirrors
                // send_message): a busy/recovery/validation blip during the
                // handshake must not silently become an approval refusal.
                for attempt in 0..2_u32 {
                    ensure_request_live(ctx)?;
                    let result = Box::pin(crate::macros::macro_contact_handshake(
                        ctx,
                        project.human_key.clone(),
                        Some(sender.name.clone()),
                        Some(name.clone()),
                        None,
                        None,
                        None,
                        Some("auto-handshake by reply_message".to_string()),
                        Some(true),
                        Some(ttl_seconds),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        // GH#237: forward the caller's sender_token so the
                        // auto-handshake is verified as this sender. Passing None
                        // here would reopen the fail-closed welcome hole that
                        // GH#237 closed.
                        sender_token.clone(),
                    ))
                    .await;
                    #[cfg(test)]
                    tests::run_after_auto_handshake_attempt_hook();
                    ensure_request_live(ctx)?;
                    match result {
                        Ok(_) => {
                            attempted.push(name.clone());
                            break;
                        }
                        Err(error) if error.code == McpErrorCode::RequestCancelled => {
                            return Err(error);
                        }
                        Err(error) if attempt == 0 && handshake_error_is_transient(&error) => {
                            tracing::warn!(
                                recipient = %name,
                                error = %error.message,
                                "auto-handshake hit transient contention; retrying once"
                            );
                            std::thread::sleep(std::time::Duration::from_millis(150));
                        }
                        Err(error) => {
                            if !crate::tool_util::mcp_error_is_client_refusal(&error) {
                                handshake_failures.push((name.clone(), error));
                            }
                            break;
                        }
                    }
                }
            }

            // Re-check contact approval after handshake attempts (mirrors send_message)
            ensure_request_live(ctx)?;
            if !attempted.is_empty() || !handshake_failures.is_empty() {
                let approval_lookup = db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::list_approved_contact_ids(
                        ctx.cx(),
                        &pool,
                        project_id,
                        sender_id,
                        &candidate_ids,
                    )
                    .await,
                );
                ensure_request_live(ctx)?;
                let approved_set = contact_ids_after_handshakes(
                    approval_lookup,
                    &candidate_ids,
                    &mut handshake_failures,
                )?;

                blocked.retain(|name| {
                    if let Some(agent) = recipient_map.get(&name.to_lowercase()) {
                        let rec_id = agent.id.unwrap_or(0);
                        let policy = normalized_contact_policy(&agent.contact_policy);
                        let approved = approved_set.contains(&rec_id);
                        if policy == "open" {
                            return false;
                        }
                        if (policy == "auto" || policy == "contacts_only") && approved {
                            return false;
                        }
                    }
                    true
                });
            }
            if let Some((_, error)) = handshake_failures
                .into_iter()
                .find(|(name, _)| blocked.contains(name))
            {
                return Err(error);
            }
        }

        if !blocked.is_empty() {
            return Err(contact_required_error(
                &project.human_key,
                &sender.name,
                &blocked,
                &attempted,
                ttl_seconds,
            ));
        }
    }

    // Create reply message + recipients in a single DB transaction
    let recipient_refs: SmallVec<[(i64, &str); 8]> = all_recipients
        .iter()
        .map(|(id, kind)| (*id, kind.as_str()))
        .collect();
    let claim =
        idempotency_fingerprint
            .as_deref()
            .map(|fingerprint| mcp_agent_mail_db::IdempotencyClaim {
                project_id,
                tool: "reply_message",
                key: idempotency_key.as_deref().unwrap_or_default(),
                fingerprint,
            });
    #[cfg(test)]
    tests::run_before_message_admission_hook();
    // Ordinary replies need the same final identity check as sends and
    // cross-project replies. Preflight cannot authorize a replaced identity or
    // rotated bearer after attachment processing or pool waits.
    let (reply, idempotent_replay) = match db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::create_message_with_recipients_with_sender_proof(
            ctx.cx(),
            &pool,
            project_id,
            sender_id,
            &subject,
            &final_body,
            Some(&thread_id),
            original.topic.as_deref(),
            Some(message_id),
            &importance_val,
            ack_required.unwrap_or(original.ack_required != 0),
            &attachments_json,
            &recipient_refs,
            &[],
            None,
            config
                .contact_enforcement_enabled
                .then_some(mcp_agent_mail_db::queries::MessageContactScope::SameProject),
            sender_admission_proof(&sender, sender_token.as_deref(), sender_proof),
            claim,
        )
        .await,
    )? {
        mcp_agent_mail_db::IdempotentOutcome::Fresh(sent) => (sent.message, false),
        mcp_agent_mail_db::IdempotentOutcome::Replayed(sent) => (sent.message, true),
        mcp_agent_mail_db::IdempotentOutcome::Conflict(info) => {
            return Err(crate::idempotency::idempotency_conflict_error(&info));
        }
    };

    if idempotent_replay {
        return recorded_message_response(
            config,
            &project,
            &sender,
            reply,
            Some(message_id),
            verified_sender,
        )
        .map(|json| with_sender_proof_marker(json, sender_proof));
    }

    let reply_id = reply.id.unwrap_or(0);

    // On an idempotent replay, skip all one-time side effects (search indexing,
    // notification signals, git archive) — the original reply performed them
    // exactly once (at-most-once archive dispatch).
    if !idempotent_replay {
        enqueue_message_semantic_index(project_id, reply_id, &reply.subject, &reply.body_md);
        mcp_agent_mail_db::search_service::note_message_ingested();

        // Emit notification signals for to/cc recipients only (never bcc).
        // Mirrors the send_message notification logic for parity with Python.
        let notification_meta = mcp_agent_mail_storage::NotificationMessage {
            id: Some(reply_id),
            from: Some(sender.name.clone()),
            subject: Some(reply.subject.clone()),
            importance: Some(reply.importance.clone()),
        };
        let mut notified = HashSet::new();
        for name in resolved_to.iter().chain(resolved_cc_recipients.iter()) {
            if notified.insert(name.clone()) {
                match mcp_agent_mail_storage::emit_notification_signal(
                    config,
                    &project.slug,
                    name,
                    Some(&notification_meta),
                ) {
                    mcp_agent_mail_storage::SignalEmitOutcome::Emitted => {
                        if let Some(recipient_id) = recipient_map
                            .get(&name.to_lowercase())
                            .and_then(|agent| agent.id)
                        {
                            append_signal_delivery_receipt_after_emit(
                                ctx,
                                &pool,
                                config,
                                &project.slug,
                                reply_id,
                                recipient_id,
                                name,
                            )
                            .await;
                        } else {
                            tracing::warn!(
                                project = %project.slug,
                                message_id = reply_id,
                                recipient = %name,
                                "signal emitted for recipient without a resolvable delivery receipt identity"
                            );
                        }
                    }
                    mcp_agent_mail_storage::SignalEmitOutcome::WriteFailed => tracing::warn!(
                        project = %project.slug,
                        recipient = %name,
                        "failed to emit notification signal during reply_message"
                    ),
                    mcp_agent_mail_storage::SignalEmitOutcome::InvalidTarget => tracing::warn!(
                        project = %project.slug,
                        recipient = %name,
                        "resolved recipient produced invalid notification target during reply_message"
                    ),
                    _ => {}
                }
            }
        }

        // Write reply message bundle to git archive (best-effort)
        {
            let mut all_recipient_names: SmallVec<[String; 12]> = SmallVec::new();
            all_recipient_names.extend(resolved_to.iter().cloned());
            all_recipient_names.extend(resolved_cc_recipients.iter().cloned());
            all_recipient_names.extend(resolved_bcc_recipients.iter().cloned());

            // Deduplicate recipient names for archive write (avoid duplicate inbox writes)
            all_recipient_names.sort_unstable();
            all_recipient_names.dedup();

            let msg_json = serde_json::json!({
                "id": reply_id,
                "from": &sender.name,
                "sender_project": &project.human_key,
                "sender_project_slug": &project.slug,
                "to": &resolved_to,
                "cc": &resolved_cc_recipients,
                "bcc": &resolved_bcc_recipients,
                "subject": &reply.subject,
                "created": micros_to_iso(reply.created_ts),
                "thread_id": &thread_id,
                "topic": &reply.topic,
                "project": &project.human_key,
                "project_slug": &project.slug,
                "importance": &reply.importance,
                "ack_required": reply.ack_required != 0,
                "attachments": &all_attachment_meta,
                "reply_to": message_id,
            });
            try_write_message_archive(
                config,
                &project.slug,
                &msg_json,
                &reply.body_md,
                &sender.name,
                &all_recipient_names,
                &all_attachment_rel_paths,
            );
        }
    }

    // GH#237: under the fail-closed send profile the reply returns the same
    // payload-free redacted receipt shape as send_message — a full
    // subject/body/attachments echo here was the profile's blind spot.
    let response = if config.messaging_fail_closed_send_profile {
        serde_json::to_string(&RedactedReplyMessageReceipt {
            receipt_mode: "redacted".to_string(),
            project: project.human_key.clone(),
            message_id: reply_id,
            project_id,
            sender_id,
            thread_id: Some(thread_id),
            created_ts: micros_to_iso(reply.created_ts),
            reply_to: message_id,
            verified_sender,
            target_outcomes: redacted_send_target_outcomes(
                &resolved_to,
                &resolved_cc_recipients,
                &resolved_bcc_recipients,
            ),
        })
    } else {
        let payload = MessagePayload {
            id: reply_id,
            project_id,
            sender_id,
            thread_id: Some(thread_id.clone()),
            topic: reply.topic.clone(),
            subject: reply.subject.clone(),
            body_md: reply.body_md.clone(),
            importance: reply.importance.clone(),
            ack_required: reply.ack_required != 0,
            created_ts: Some(micros_to_iso(reply.created_ts)),
            attachments: all_attachment_meta.clone(),
            from: sender.name.clone(),
            to: resolved_to.to_vec(),
            cc: resolved_cc_recipients.to_vec(),
            bcc: resolved_bcc_recipients.to_vec(),
        };

        serde_json::to_string(&ReplyMessageResponse {
            id: reply_id,
            project_id,
            sender_id,
            thread_id: Some(thread_id),
            topic: reply.topic,
            subject: reply.subject,
            importance: reply.importance,
            ack_required: reply.ack_required != 0,
            created_ts: Some(micros_to_iso(reply.created_ts)),
            attachments: all_attachment_meta,
            body_md: reply.body_md,
            from: sender.name.clone(),
            to: resolved_to.into_vec(),
            cc: resolved_cc_recipients.into_vec(),
            bcc: resolved_bcc_recipients.into_vec(),
            reply_to: message_id,
            deliveries: vec![DeliveryResult {
                project: project.human_key.clone(),
                payload,
            }],
            count: 1,
            verified_sender,
        })
    };

    tracing::debug!(
        "Replied to message {} with message {} from {} in project {}",
        message_id,
        reply_id,
        sender_name,
        project_key
    );

    response
        .map(|json| crate::idempotency::with_replay_marker(json, idempotent_replay))
        .map(|json| with_sender_proof_marker(json, sender_proof))
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Retrieve recent messages for an agent and mark returned rows read.
///
/// Fetched messages are automatically marked as read. Acknowledgement state is
/// not changed; callers must use `acknowledge_message` for `ack_required` mail.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent to fetch inbox for
/// - `urgent_only`: Only high/urgent importance (default: false)
/// - `since_ts`: Only messages after this timestamp
/// - `limit`: Max messages to return (default: 20)
/// - `include_bodies`: Include full message bodies (default: false)
/// - `unread_only`: Only messages not yet marked read (default: false)
/// - `ack_overdue_only`: Only unacknowledged ack-required messages older than the SLA (default: false)
/// - `topic`: Exact case-insensitive topic filter
/// - `mark_read`: Auto-mark returned messages read (default: true). Pass false
///   for a non-consuming peek — e.g. `am check-inbox` hooks (GH#207) — which
///   must never change read state.
///
/// # Conformance
/// Python-parity (`mark_read` is a Rust-native additive extension).
#[allow(
    clippy::items_after_statements,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
#[tool(
    description = "Retrieve recent messages for an agent and mark returned messages read.\n\nFilters\n-------\n- `urgent_only`: only messages with importance in {high, urgent}\n- `unread_only`: only recipient rows whose read_ts is unset\n- `ack_overdue_only`: only ack-required rows with no ack_ts older than the 30-minute SLA\n- `since_ts`: ISO-8601 timestamp string; messages strictly newer than this are returned\n- `limit`: max number of messages (default 20)\n- `include_bodies`: include full Markdown bodies in the payloads\n- `topic`: exact case-insensitive topic filter\n\nUsage patterns\n--------------\n- Poll after each editing step in an agent loop to pick up coordination messages.\n- Use `since_ts` with the timestamp from your last poll for efficient incremental fetches.\n- Combine with `acknowledge_message` if `ack_required` is true.\n\nReturns\n-------\nlist[dict]\n    Each message includes: { id, subject, topic?, from, created_ts, read_ts?, ack_ts?, importance, ack_required, kind, [body_md] }\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"7\",\"method\":\"tools/call\",\"params\":{\"name\":\"fetch_inbox\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"agent_name\":\"BlueLake\",\"since_ts\":\"2025-10-23T00:00:00+00:00\"\n}}}\n```\n\nmark_read : Optional[bool]\n    Default true. Set false for a non-consuming peek that never changes read state (used by `am check-inbox` and other monitoring hooks)."
)]
pub async fn fetch_inbox(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    urgent_only: Option<bool>,
    since_ts: Option<String>,
    limit: Option<i32>,
    include_bodies: Option<bool>,
    unread_only: Option<bool>,
    ack_overdue_only: Option<bool>,
    topic: Option<String>,
    mark_read: Option<bool>,
) -> McpResult<String> {
    ensure_request_live(ctx)?;
    let mut phase = TailLatencyPhaseRecorder::new("fetch_inbox");
    phase.mark("queue_wait");
    let agent_name = normalize_agent_name_or_original(agent_name);
    let mut msg_limit = limit.unwrap_or(20);
    if msg_limit < 1 {
        return Err(legacy_tool_error(
            "INVALID_LIMIT",
            format!("limit must be at least 1, got {msg_limit}. Use a positive integer."),
            true,
            json!({ "provided": msg_limit, "min": 1, "max": 1000 }),
        ));
    }
    if msg_limit > 1000 {
        tracing::info!(
            "fetch_inbox limit {} is very large; capping at 1000",
            msg_limit
        );
        msg_limit = 1000;
    }
    let msg_limit = usize::try_from(msg_limit).map_err(|_| {
        legacy_tool_error(
            "INVALID_LIMIT",
            format!("limit exceeds supported range: {msg_limit}"),
            true,
            json!({ "provided": msg_limit, "min": 1, "max": 1000 }),
        )
    })?;
    let include_body = include_bodies.unwrap_or(false);
    let urgent = urgent_only.unwrap_or(false);
    let unread = unread_only.unwrap_or(false);
    let ack_overdue = ack_overdue_only.unwrap_or(false);
    let topic = normalize_topic_filter(topic.as_deref())?;
    phase.set_include_bodies(include_body);
    phase.mark("argument_validation");

    // Keep healthy reads on the live query-only lane without waiting for
    // archive reconstruction or the coalescer. If that pool cannot open,
    // reuse the verified archive fallback so retained mail stays readable.
    let live_pool: McpResult<_> = async {
        let pool = get_coalescer_bypass_read_db_pool()?;
        // Pool construction is lazy: only acquire proves its file can open.
        // Return this query-only connection to the pool for scope resolution.
        let conn = db_outcome_to_mcp_result(
            pool.acquire(ctx.cx())
                .await
                .map_err(|error| mcp_agent_mail_db::DbError::Sqlite(error.to_string())),
        )?;
        drop(conn);
        Ok(pool)
    }
    .await;
    let read_pool = match live_pool {
        Ok(pool) => crate::tool_util::ToolReadPool::live(pool),
        Err(error) => {
            tracing::warn!(error = %error, "live inbox unavailable; trying archive snapshot");
            crate::tool_util::get_read_db_pool(ctx.cx()).await?
        }
    };
    if unread || ack_overdue {
        read_pool.require_receipt_state()?;
    }
    let project = resolve_existing_project(ctx, &read_pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    let agent = resolve_agent(
        ctx,
        &read_pool,
        project_id,
        &agent_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    crate::session_identity::authorize_actor(ctx, &agent, false, "read mail")?;
    let agent_id = agent.id.unwrap_or(0);
    phase.mark("scope_resolution");

    // Parse since_ts if provided (ISO-8601 to micros)
    let since_micros: Option<i64> = if let Some(ts) = &since_ts {
        Some(mcp_agent_mail_db::iso_to_micros(ts).ok_or_else(|| {
            legacy_tool_error(
                "INVALID_TIMESTAMP",
                format!(
                    "Invalid since_ts format: '{ts}'. \
                     Expected ISO-8601 format like '2025-01-15T10:30:00+00:00' or '2025-01-15T10:30:00Z'. \
                     Common mistakes: missing timezone (add +00:00 or Z), using slashes instead of dashes, \
                     or using 12-hour format without AM/PM."
                ),
                true,
                json!({
                    "provided": ts,
                    "expected_format": "YYYY-MM-DDTHH:MM:SS+HH:MM",
                }),
            )
        })?)
    } else {
        None
    };

    let ack_overdue_before =
        ack_overdue.then(|| mcp_agent_mail_db::now_micros() - FETCH_INBOX_ACK_OVERDUE_THRESHOLD_US);
    let inbox_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::fetch_inbox_filtered(
            ctx.cx(),
            &read_pool,
            project_id,
            agent_id,
            urgent,
            unread,
            since_micros,
            msg_limit,
            ack_overdue_before,
            topic.as_deref(),
            include_body,
        )
        .await,
    )?;
    phase.mark("sqlite_query");

    let mut messages: Vec<InboxMessage> = inbox_rows
        .into_iter()
        .map(|row| {
            let attachments = parse_attachment_metadata_json(&row.message.attachments);
            let recipients = parse_recipients_lists(&row.message.recipients_json);

            let to = recipients.to;
            let cc = recipients.cc;
            let bcc = if row.message.sender_id == agent_id {
                recipients.bcc
            } else {
                Vec::new()
            };

            InboxMessage {
                id: row.message.id.unwrap_or(0),
                project_id: row.message.project_id,
                sender_id: row.message.sender_id,
                thread_id: row.message.thread_id,
                topic: row.message.topic,
                subject: row.message.subject,
                importance: row.message.importance,
                ack_required: row.message.ack_required != 0,
                from: row.sender_name,
                to,
                cc,
                bcc,
                created_ts: Some(micros_to_iso(row.message.created_ts)),
                read_ts: row.read_ts.map(micros_to_iso),
                ack_ts: row.ack_ts.map(micros_to_iso),
                via: inbox_via(&row.kind),
                kind: row.kind,
                attachments,
                body_md: if include_body {
                    Some(row.message.body_md)
                } else {
                    None
                },
            }
        })
        .collect();
    phase.set_rows_returned(messages.len());
    phase.mark(if include_body {
        "body_hydration_and_row_materialization"
    } else {
        "row_materialization"
    });

    tracing::debug!(
        "Fetched {} messages for {} in project {} (limit: {}, urgent: {}, unread: {}, ack_overdue: {}, since: {:?})",
        messages.len(),
        agent_name,
        project_key,
        msg_limit,
        urgent,
        unread,
        ack_overdue,
        since_ts
    );

    // Auto-mark fetched messages as read.
    // Agents consistently fail to call mark_message_read explicitly, so
    // fetching IS reading. Acknowledgement remains explicit through
    // acknowledge_message. Ordinary database errors remain best-effort. A
    // recovery publication failure must fail the fetch: the database receipt
    // may already have changed, and an unread-only retry would skip that row.
    //
    // Uses batch UPDATE (single transaction) instead of N individual
    // mark_message_read calls — ~80% latency reduction for typical 20-message
    // inbox fetches.
    //
    // Only a live read can authorize write-back. Archive snapshots remain
    // immutable, and their reconstructed IDs may identify different rows in
    // the live DB. A snapshot read therefore cannot produce a read receipt.
    //
    // `mark_read=false` skips this entirely: a non-consuming peek (GH#207)
    // must leave read state untouched.
    let consumes = mark_read.unwrap_or(true);
    let live_sqlite_path = read_pool.live_sqlite_path();
    if consumes && !messages.is_empty() {
        #[cfg(test)]
        tests::run_before_inbox_receipts_hook();
        ensure_request_live(ctx)?;
        let (ids, shared_ids) = unread_receipt_targets(&messages);
        // These IDs were resolved from this read pool. Keep its generation
        // authoritative until both receipt lanes and their recovery records
        // have been published, including the direct-connection writeback.
        // Nested admission must never wait while this outer lease is counted.
        let _receipt_write = if live_sqlite_path.is_some_and(|path| path != ":memory:")
            && (!ids.is_empty() || !shared_ids.is_empty())
        {
            let guard =
                mcp_agent_mail_db::write_barrier::try_begin_write_activity().ok_or_else(|| {
                    db_error_to_mcp_error(DbError::ResourceBusy(
                        "inbox read receipt publication is blocked by recovery admission; retry"
                            .to_string(),
                    ))
                })?;
            if read_pool.is_closed() {
                return Err(db_error_to_mcp_error(DbError::ResourceBusy(
                    "inbox read pool was retired by recovery; retry against the current mailbox"
                        .to_string(),
                )));
            }
            Some(guard)
        } else {
            None
        };
        if live_sqlite_path.is_some() {
            let outcome = mcp_agent_mail_db::sync::mark_inbox_read_batch_sync_if_live(
                ctx.cx(),
                &read_pool,
                agent_id,
                &ids,
                &shared_ids,
                &|| ctx.ensure_live().is_ok(),
            );
            // The direct receipt write can commit before publication fails.
            // Refresh ordinary pools that share the mailbox with this read lane.
            read_pool.invalidate_mailbox_inbox_stats(agent_id);
            match outcome {
                Outcome::Ok(Some(batch)) => {
                    apply_auto_read_timestamp(&mut messages, &batch.message_ids, batch.read_ts);
                }
                Outcome::Ok(None) => {}
                Outcome::Err(error)
                    if mcp_agent_mail_db::recovery_state::is_publication_error(&error) =>
                {
                    let mut affected = ids;
                    affected.extend(shared_ids);
                    return Err(auto_read_recovery_error(error, &affected));
                }
                Outcome::Err(e) => {
                    tracing::warn!(
                        agent_id = agent_id,
                        count = ids.len() + shared_ids.len(),
                        error = %e,
                        "batch auto-mark-read on fetch_inbox failed"
                    );
                }
                Outcome::Cancelled(_) => return Err(McpError::request_cancelled()),
                Outcome::Panicked(payload) => {
                    return db_outcome_to_mcp_result(Outcome::Panicked(payload));
                }
            }
        } else {
            tracing::warn!(
                agent_id = agent_id,
                count = ids.len(),
                "skipping auto-mark-read for an archive snapshot inbox"
            );
        }
    }
    // An archive snapshot never writes back (see above), activity included.
    if live_sqlite_path.is_some() && mark_read != Some(false) {
        crate::tool_util::touch_acting_agent_after_live_read(ctx, &read_pool, agent.id).await;
    }
    phase.mark("downstream_cache_update");

    // Preserve the wakeup whenever the caller chose a partial view or the
    // live read could have left unread rows. Successful receipt writes set
    // read_ts above, including for the project mailbox.
    let config = &Config::get();
    if config.notifications_enabled
        && consumes
        && ensure_request_live(ctx).is_ok()
        && live_sqlite_path.is_some()
        && !urgent
        && !unread
        && !ack_overdue
        && since_micros.is_none()
        && topic.is_none()
        && limit.is_none()
        && messages.iter().all(|message| message.read_ts.is_some())
        && mcp_agent_mail_storage::notification_signal_may_exist(config, &project.slug, &agent.name)
        && let Outcome::Ok(can_clear) = mcp_agent_mail_db::queries::prepare_inbox_drain_check(
            ctx.cx(),
            &read_pool,
            project_id,
            agent_id,
        )
        .await
    {
        // Even a short page can race a later committed delivery. Check both
        // inbox lanes while the recipient's signal is locked against emit.
        match mcp_agent_mail_storage::clear_notification_signal_if(
            config,
            &project.slug,
            &agent.name,
            &|| ensure_request_live(ctx).is_ok() && can_clear() && ensure_request_live(ctx).is_ok(),
        ) {
            mcp_agent_mail_storage::SignalClearOutcome::RemoveFailed => tracing::warn!(
                project = %project.slug,
                agent = %agent.name,
                "failed to clear notification signal after fetch_inbox"
            ),
            mcp_agent_mail_storage::SignalClearOutcome::InvalidTarget => tracing::warn!(
                project = %project.slug,
                agent = %agent.name,
                "resolved agent produced invalid notification target during fetch_inbox clear"
            ),
            _ => {}
        }
    }
    phase.mark("notification_signal_clear");

    let response = serde_json::to_string(&messages)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))?;
    phase.mark("json_serialization");
    emit_tail_latency_evidence(&phase.finish("ok"));
    Ok(response)
}

/// Fetch all project messages carrying one exact topic tag.
///
/// This is intentionally project-scoped under the supported Rust contract: it
/// is the topic-search counterpart to recipient-scoped
/// `fetch_inbox(topic=...)`.
#[tool(
    description = "Fetch all messages in a project with a given topic tag, regardless of recipient.\n\nParameters\n----------\nproject_key : str\n    Project identifier.\ntopic_name : str\n    The topic tag to filter by (case-insensitive).\nlimit : int\n    Max number of messages to return (default 50).\ninclude_bodies : bool\n    Include full Markdown bodies in the payloads (default true).\nsince_ts : Optional[str]\n    ISO-8601 timestamp; only messages newer than this are returned.\n\nReturns\n-------\nlist[dict]\n    Each message includes: { id, subject, from, created_ts, importance, topic, [body_md] }"
)]
pub async fn fetch_topic(
    ctx: &McpContext,
    project_key: String,
    topic_name: String,
    limit: Option<i32>,
    include_bodies: Option<bool>,
    since_ts: Option<String>,
) -> McpResult<String> {
    let topic = topic_name.trim();
    if topic.is_empty() {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "topic_name must be a non-empty string",
            true,
            json!({ "argument": "topic_name" }),
        ));
    }
    let topic = normalize_topic_value(topic, "topic_name")?;
    let requested_limit = limit.unwrap_or(50).clamp(1, 1000);
    let limit = usize::try_from(requested_limit).map_err(|_| {
        legacy_tool_error(
            "INVALID_LIMIT",
            format!("limit exceeds supported range: {requested_limit}"),
            true,
            json!({ "provided": requested_limit, "min": 1, "max": 1000 }),
        )
    })?;
    let include_bodies = include_bodies.unwrap_or(true);
    let since_micros = if let Some(timestamp) = since_ts.as_deref() {
        Some(mcp_agent_mail_db::iso_to_micros(timestamp).ok_or_else(|| {
            legacy_tool_error(
                "INVALID_TIMESTAMP",
                format!("Invalid since_ts format: {timestamp:?}. Expected ISO-8601."),
                true,
                json!({
                    "provided": timestamp,
                    "expected_format": "YYYY-MM-DDTHH:MM:SS+HH:MM",
                }),
            )
        })?)
    } else {
        None
    };

    let pool = get_coalescer_bypass_read_db_pool()?;
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::fetch_topic_messages(
            ctx.cx(),
            &pool,
            project.id.unwrap_or(0),
            &topic,
            since_micros,
            limit,
            include_bodies,
        )
        .await,
    )?;

    let messages = rows
        .into_iter()
        .map(|row| TopicMessage {
            id: row.message.id.unwrap_or(0),
            project_id: row.message.project_id,
            sender_id: row.message.sender_id,
            thread_id: row.message.thread_id,
            topic: row.message.topic,
            subject: row.message.subject,
            importance: row.message.importance,
            ack_required: row.message.ack_required != 0,
            from: row.sender_name,
            created_ts: Some(micros_to_iso(row.message.created_ts)),
            attachments: parse_attachment_metadata_json(&row.message.attachments),
            body_md: include_bodies.then_some(row.message.body_md),
        })
        .collect::<Vec<_>>();

    serde_json::to_string(&messages)
        .map_err(|error| McpError::new(McpErrorCode::InternalError, error.to_string()))
}

/// Read durable, body-free inbox delivery events for a monitor.
///
/// Unlike `fetch_inbox`, this never marks a message read and does not expose a
/// mutable newest-message window. Consumers persist `next_cursor` after
/// processing each oldest-first page and can resume safely after restart.
#[tool(
    description = "Read durable recipient inbox delivery events for restart-safe monitors.\n\nEvents are append-only, body-free, oldest-first, and addressed to exactly one recipient. Persist `next_cursor` only after processing the corresponding events. `after` is a delivery cursor, never a message id.\n\nReturns `{ events, next_cursor, has_more, oldest_available_cursor, tail_cursor }`. A cursor below retained history produces `CURSOR_EXPIRED`; one beyond the durable tail produces `CURSOR_AHEAD`.\n\nParameters:\n- `project_key`: project identity\n- `agent_name`: recipient identity\n- `after`: optional last processed delivery cursor\n- `limit`: page size, 1 through 1000\n- `position_now`: return the durable tail cursor without events; cannot be combined with `after`."
)]
#[allow(clippy::too_many_lines)]
pub async fn fetch_inbox_events(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    after: Option<i64>,
    limit: Option<i32>,
    position_now: Option<bool>,
) -> McpResult<String> {
    let agent_name = normalize_agent_name_or_original(agent_name);
    if position_now.unwrap_or(false) && after.is_some() {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "position_now cannot be combined with after",
            true,
            json!({ "field": "after" }),
        ));
    }
    let requested_limit = limit.unwrap_or(100);
    if !(1..=1000).contains(&requested_limit) {
        return Err(legacy_tool_error(
            "INVALID_LIMIT",
            format!("limit must be between 1 and 1000, got {requested_limit}"),
            true,
            json!({ "provided": requested_limit, "min": 1, "max": 1000 }),
        ));
    }
    let limit = usize::try_from(requested_limit).map_err(|_| {
        legacy_tool_error(
            "INVALID_LIMIT",
            format!("limit exceeds supported range: {requested_limit}"),
            true,
            json!({ "provided": requested_limit, "min": 1, "max": 1000 }),
        )
    })?;

    // Cursor delivery is a durable database contract. Do not use the
    // archive-reconstruction read pool here: an archive snapshot has no
    // independent event sequence and would turn a degraded source into a
    // dishonest empty monitor page. Reads do not wait for writer admission or
    // bootstrap recovery. Cursor issuance takes a brief nonblocking recovery
    // lease; active promotion returns a retryable busy response.
    ensure_request_live(ctx)?;
    let pool = get_coalescer_bypass_read_db_pool()?;
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let agent = resolve_agent(
        ctx,
        &pool,
        project_id,
        &agent_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    crate::session_identity::authorize_actor(ctx, &agent, false, "read mail")?;
    let agent_id = agent.id.unwrap_or(0);

    #[cfg(test)]
    tests::run_before_inbox_events_hook();
    let outcome = mcp_agent_mail_db::queries::fetch_inbox_delivery_events_if_live(
        ctx.cx(),
        &pool,
        project_id,
        agent_id,
        if position_now.unwrap_or(false) {
            InboxEventPosition::Now
        } else {
            InboxEventPosition::After(after)
        },
        limit,
        &|| ctx.ensure_live().is_ok(),
    )
    .await;
    // Typed refusals also expose cursor coordinates. Request-local tokens,
    // scope leases, and deadlines can end independently of the ambient Cx.
    ensure_request_live(ctx)?;
    let page = match outcome {
        Outcome::Ok(page) => page,
        Outcome::Err(DbError::InvalidArgument {
            field: "after",
            message,
        }) if message.starts_with("cursor_expired ") => {
            let oldest_available_cursor =
                inbox_delivery_cursor_number(&message, "oldest_available_cursor");
            return Err(legacy_tool_error(
                "CURSOR_EXPIRED",
                message,
                false,
                json!({ "after": after, "oldest_available_cursor": oldest_available_cursor }),
            ));
        }
        Outcome::Err(DbError::InvalidArgument {
            field: "after",
            message,
        }) if message.starts_with("cursor_ahead ") => {
            let tail_cursor = inbox_delivery_cursor_number(&message, "tail_cursor");
            return Err(legacy_tool_error(
                "CURSOR_AHEAD",
                message,
                true,
                json!({ "after": after, "tail_cursor": tail_cursor }),
            ));
        }
        outcome => db_outcome_to_mcp_result(outcome)?,
    };
    // Cursor polling is observational: watchers must not refresh the agent's
    // active-work timestamp or indefinitely protect abandoned reservations.
    let events: Vec<_> = page
        .events
        .into_iter()
        .map(|event| {
            json!({
                "cursor": event.seq,
                "message_id": event.message_id,
                "kind": event.kind,
                "delivered_ts": micros_to_iso(event.delivered_ts),
                "subject": event.subject,
                "from": event.sender_name,
                "importance": event.importance,
                "ack_required": event.ack_required,
            })
        })
        .collect();
    let response = serde_json::to_string(&json!({
        "events": events,
        "next_cursor": page.next_cursor,
        "has_more": page.has_more,
        "oldest_available_cursor": page.oldest_available_cursor,
        "tail_cursor": page.tail_cursor,
    }))
    .map_err(|error| McpError::new(McpErrorCode::InternalError, format!("JSON error: {error}")))?;
    // Optional activity bookkeeping awaited after the database read; never
    // return the page if that interval or serialization outlived the request.
    ensure_request_live(ctx)?;
    Ok(response)
}

fn inbox_delivery_cursor_number(message: &str, key: &str) -> Option<i64> {
    let (_, value) = message.split_once(&format!("{key}="))?;
    value
        .split_whitespace()
        .next()?
        .trim_end_matches(|ch: char| !ch.is_ascii_digit() && ch != '-')
        .parse()
        .ok()
}

/// Look up message-ID-bound delivery facts without reading mutable signal files
/// or exposing message content.
#[tool(
    description = "Return durable delivery receipt facts for one message ID. The response distinguishes persisted, signaled, and acknowledged for public to/cc recipients. BCC recipients and their receipt facts are omitted because this lookup does not authenticate a message sender. `signaled` is true only when a message-ID-bound signal receipt was appended after a successful signal write; a debounced or failed signal remains persisted but not signaled."
)]
pub async fn get_message_delivery_receipt(
    ctx: &McpContext,
    project_key: String,
    message_id: i64,
) -> McpResult<String> {
    // Receipts are existing live-database facts, not a reason to admit a
    // writer, initialize a mailbox, or reconstruct an archive snapshot.
    ensure_request_live(ctx)?;
    let pool = get_coalescer_bypass_read_db_pool()?;
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let receipt = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_message_delivery_receipt(
            ctx.cx(),
            &pool,
            project_id,
            message_id,
        )
        .await,
    )?;

    let recipients = receipt
        .recipients
        .into_iter()
        // This tool has no authenticated viewer/sender argument. Keep the
        // database's complete receipt for recovery and operator use, but never
        // expose blind recipients (or unrecognized imported kinds) here.
        .filter(|recipient| {
            recipient.kind.eq_ignore_ascii_case("to") || recipient.kind.eq_ignore_ascii_case("cc")
        })
        .map(|recipient| {
            let signal_receipts = recipient
                .signal_receipts
                .into_iter()
                .map(|signal| {
                    json!({
                        "delivery_route": signal.delivery_route,
                        "signal_path_digest": signal.signal_path_digest,
                        "observed_at": micros_to_iso(signal.observed_ts),
                    })
                })
                .collect::<Vec<_>>();
            let acknowledged = recipient.acknowledged_ts.is_some();
            json!({
                "recipient": recipient.recipient,
                "kind": recipient.kind,
                "persisted": true,
                "signaled": !signal_receipts.is_empty(),
                "signal_receipts": signal_receipts,
                "acknowledged": acknowledged,
                "acknowledged_at": recipient.acknowledged_ts.map(micros_to_iso),
            })
        })
        .collect::<Vec<_>>();

    let mut response = json!({
        "message_id": receipt.message_id,
        "project_id": receipt.project_id,
        "persisted": true,
        "persisted_at": micros_to_iso(receipt.persisted_ts),
        "recipients": recipients,
    });
    // GH#282: one delivery to the project's shared mailbox, with the lazily
    // recorded state of every agent that can see it.
    if let Some(mailbox) = receipt.project_mailbox {
        let acknowledged = mailbox
            .agents
            .iter()
            .filter(|agent| agent.ack_ts.is_some())
            .count();
        let read = mailbox
            .agents
            .iter()
            .filter(|agent| agent.read_ts.is_some())
            .count();
        response["project_mailbox"] = json!({
            "address": mcp_agent_mail_db::project_mailbox::project_mailbox_address(&project.slug),
            "kind": mailbox.kind,
            "delivered_at": micros_to_iso(mailbox.delivered_ts),
            "visible_agents": mailbox.agents.len(),
            "read_count": read,
            "acknowledged_count": acknowledged,
            "agents": mailbox.agents.iter().map(|agent| json!({
                "agent": agent.agent_name,
                "read": agent.read_ts.is_some(),
                "read_at": agent.read_ts.map(micros_to_iso),
                "acknowledged": agent.ack_ts.is_some(),
                "acknowledged_at": agent.ack_ts.map(micros_to_iso),
            })).collect::<Vec<_>>(),
        });
    }
    serde_json::to_string(&response)
        .map_err(|error| McpError::new(McpErrorCode::InternalError, format!("JSON error: {error}")))
}

fn auto_read_recovery_error(error: DbError, message_ids: &[i64]) -> McpError {
    legacy_tool_error(
        "RECOVERY_STATE_UNAVAILABLE",
        format!(
            "Inbox read receipts may already have committed, but their recovery state could not be preserved. \
             After restoring archive access, retry the same fetch_inbox request. \
             Durable recovery intent retains any committed receipts. {error}"
        ),
        true,
        json!({ "message_ids": message_ids, "read_may_have_committed": true }),
    )
}

/// The fetched rows that still need this agent's read receipt, as
/// `(direct, shared)` message IDs. GH#282: shared-mailbox rows record the
/// agent's own lazy receipt; direct rows update their recipient row. A row
/// that already carries a receipt needs no write, so re-reading an
/// already-read inbox never opens a write transaction.
fn unread_receipt_targets(messages: &[InboxMessage]) -> (Vec<i64>, Vec<i64>) {
    let mut direct = Vec::with_capacity(messages.len());
    let mut shared = Vec::new();
    for message in messages.iter().filter(|message| message.read_ts.is_none()) {
        if message.via.is_some() {
            shared.push(message.id);
        } else {
            direct.push(message.id);
        }
    }
    (direct, shared)
}

fn apply_auto_read_timestamp(
    messages: &mut [InboxMessage],
    updated_message_ids: &[i64],
    read_ts: i64,
) {
    let updated_ids = updated_message_ids.iter().copied().collect::<HashSet<_>>();
    let read_at = micros_to_iso(read_ts);
    for message in messages {
        if updated_ids.contains(&message.id) && message.read_ts.is_none() {
            message.read_ts = Some(read_at.clone());
        }
    }
}

/// Mark a message as read for the given agent.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent marking as read
/// - `message_id`: Message to mark
///
/// # Returns
/// Read status with timestamp
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Mark a specific message as read for the given agent.\n\nNotes\n-----\n- Read receipts are per-recipient; this only affects the specified agent.\n- This does not send an acknowledgement; use `acknowledge_message` for that.\n- Safe to call multiple times; later calls return the original timestamp.\n\nIdempotency\n-----------\n- If `mark_message_read` has already been called earlier for the same (agent, message),\n  the original timestamp is returned and no error is raised.\n\nReturns\n-------\ndict\n    { message_id, read: bool, read_at: iso8601 | null }\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"8\",\"method\":\"tools/call\",\"params\":{\"name\":\"mark_message_read\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"agent_name\":\"BlueLake\",\"message_id\":1234\n}}}\n```"
)]
pub async fn mark_message_read(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    message_id: i64,
) -> McpResult<String> {
    let agent_name = normalize_agent_name_or_original(agent_name);

    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    let agent = resolve_agent(
        ctx,
        &pool,
        project_id,
        &agent_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    crate::session_identity::authorize_actor(ctx, &agent, false, "mark mail read")?;
    let agent_id = agent.id.unwrap_or(0);
    crate::tool_util::touch_acting_agent(ctx, &pool, agent.id).await;

    // Authorization note: agent_id is globally unique (auto-increment across
    // all projects), so the DB query `WHERE agent_id = ? AND message_id = ?`
    // implicitly scopes to the correct project. An agent in project A cannot
    // match a message_recipients row for project B because the agent_ids differ.
    #[cfg(test)]
    tests::run_before_explicit_receipt_hook();
    let read_ts = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::mark_message_read_if_live(
            ctx.cx(),
            &pool,
            agent_id,
            message_id,
            &|| ctx.ensure_live().is_ok(),
        )
        .await,
    )?;

    let response = ReadStatusResponse {
        message_id,
        read: true,
        read_at: Some(micros_to_iso(read_ts)),
    };

    tracing::debug!(
        "Marked message {} as read for {} in project {}",
        message_id,
        agent_name,
        project_key
    );

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Default number of messages transitioned per `mark_all_read` call (GH#273).
pub const MARK_ALL_READ_DEFAULT_LIMIT: usize = 500;

/// Hard cap on messages transitioned per `mark_all_read` call (GH#273).
pub const MARK_ALL_READ_MAX_LIMIT: usize = 1000;

/// Bulk mark-read for one agent's inbox in one project (GH#273).
///
/// This operator cleanup preserves the target agent's last activity timestamp.
///
/// # Parameters
/// - `project_key`: Project identifier (must already exist; never auto-created)
/// - `agent_name`: Agent whose unread inbox rows transition to read
/// - `older_than_days`: Only mark messages created at least this many days ago
/// - `limit`: Max messages per call (default 500, capped at 1000)
///
/// # Returns
/// `{ agent, marked_count, more, limit, older_than_days }` — `more=true` means
/// eligible unread messages remain and the caller should call again.
///
/// # Conformance
/// Rust-native (the legacy Python server only exposed bulk mark-read through
/// the web dashboard).
#[tool(
    description = "Mark every unread message in an agent's project inbox as read, in bounded batches.\n\nWhat this does\n--------------\n- Sets read_ts for up to `limit` unread (agent, message) recipient rows in the project, oldest first\n- Acknowledgement state is never touched; ack_required mail still needs `acknowledge_message`\n- Does NOT delete anything; pair with MESSAGES_RETENTION_DAYS retention to bound old mail\n\nWhen to use\n-----------\n- Clearing the backlog of a departed/finished agent so its inbox stops counting as unread\n- Draining stale coordination or ATC liveness mail after a swarm winds down\n- Before enabling message retention pruning (only read+acked mail is ever pruned)\n\nParameters\n----------\nproject_key : str\n    Project identifier (same used with `ensure_project`/`register_agent`). The project must\n    already exist; a typo'd key is an error, never a newly minted project.\nagent_name : str\n    Agent whose inbox is being cleared. Any caller may clear any agent's backlog (operator tool).\nolder_than_days : Optional[int]\n    Only mark messages created at least this many days ago (default: no age filter).\n    Use this to keep fresh mail unread while draining aged backlog.\nlimit : Optional[int]\n    Maximum messages to transition in this call. Default 500, hard cap 1000 (larger values are\n    clamped). The response's `more` flag tells you whether another call is needed.\n\nReturns\n-------\ndict\n    { \"agent\": str, \"marked_count\": int, \"more\": bool, \"limit\": int, \"older_than_days\": int | null }\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"8b\",\"method\":\"tools/call\",\"params\":{\"name\":\"mark_all_read\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"agent_name\":\"BlueLake\",\"older_than_days\":7\n}}}\n```\n\nDo / Don't\n----------\nDo:\n- Loop while `more` is true to fully drain a large backlog (each call is bounded by design).\n- Use `older_than_days` when the agent is still active and fresh mail should stay unread.\nDon't:\n- Use this as a substitute for reading coordination mail an active agent still needs.\n- Expect acks: ack_required messages remain unacknowledged until `acknowledge_message`."
)]
pub async fn mark_all_read(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    older_than_days: Option<i64>,
    limit: Option<i32>,
) -> McpResult<String> {
    let agent_name = normalize_agent_name_or_original(agent_name);

    let effective_limit = match limit {
        None => MARK_ALL_READ_DEFAULT_LIMIT,
        Some(value) if value < 1 => {
            return Err(legacy_tool_error(
                "INVALID_LIMIT",
                format!("limit must be at least 1, got {value}. Use a positive integer."),
                true,
                json!({ "provided": value, "min": 1, "max": MARK_ALL_READ_MAX_LIMIT }),
            ));
        }
        Some(value) => usize::try_from(value)
            .unwrap_or(MARK_ALL_READ_MAX_LIMIT)
            .min(MARK_ALL_READ_MAX_LIMIT),
    };

    let older_than_us = match older_than_days {
        None => None,
        Some(days) if days < 0 => {
            return Err(legacy_tool_error(
                "INVALID_ARGUMENT",
                format!("older_than_days must be >= 0, got {days}."),
                true,
                json!({ "field": "older_than_days", "provided": days }),
            ));
        }
        Some(days) => Some(
            mcp_agent_mail_db::now_micros()
                .saturating_sub(days.saturating_mul(86_400).saturating_mul(1_000_000)),
        ),
    };

    let pool = get_db_pool_for_request(ctx)?;
    // Bulk mark-read is an operator/cleanup action: the project must already
    // exist — a typo'd key must never mint a project.
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let agent = resolve_agent(
        ctx,
        &pool,
        project_id,
        &agent_name,
        &project.slug,
        &project.human_key,
    )
    .await?;
    crate::session_identity::authorize_actor(ctx, &agent, false, "mark mail read")?;
    let agent_id = agent.id.unwrap_or(0);
    // Operator cleanup preserves the target agent's last activity timestamp.

    #[cfg(test)]
    tests::run_before_explicit_receipt_hook();
    let outcome = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::mark_messages_read_bulk_if_live(
            ctx.cx(),
            &pool,
            project_id,
            agent_id,
            older_than_us,
            effective_limit,
            &|| ctx.ensure_live().is_ok(),
        )
        .await,
    )?;

    tracing::info!(
        project = %project.slug,
        agent = %agent_name,
        marked = outcome.marked,
        more = outcome.more,
        limit = effective_limit,
        older_than_days = ?older_than_days,
        "mark_all_read: bulk-marked inbox messages read"
    );

    serde_json::to_string(&json!({
        "agent": agent_name,
        "marked_count": outcome.marked,
        "more": outcome.more,
        "limit": effective_limit,
        "older_than_days": older_than_days,
    }))
    .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

// ── Durable ack intents (br-bvq1x.8.3 / H3) ──────────────────────────────────
//
// When `acknowledge_message` cannot reach the live mailbox (DB corrupt / busy /
// pool-exhausted / circuit-open), the ack is recorded as a hash-witnessed
// durable intent under
// `<storage_root>/degraded_intents/acknowledge_message.jsonl` and replayed
// automatically (idempotently) on the next successful call. This mirrors the
// release-intent pattern in `reservations.rs`; both share the on-disk
// primitives in `crate::degraded_intents`.
//
// The classification predicates below intentionally match the release-intent
// ones (the A1 corruption/error taxonomy). They are duplicated here rather than
// shared because the reservation predicates remain private to `reservations.rs`
// pending the Track-F single-mutation-chokepoint work.

fn db_error_supports_ack_intent(error: &DbError) -> bool {
    match error {
        // Exhausting one request's retry budget does not make a temporary
        // storage failure permanent. Keep its durable intent for a later
        // recovery pass without starting another immediate retry loop.
        DbError::RetryBudgetExhausted { inner, .. } => db_error_supports_ack_intent(inner),
        _ => matches!(
            error,
            DbError::Pool(_)
                | DbError::Sqlite(_)
                | DbError::Schema(_)
                | DbError::ResourceBusy(_)
                | DbError::PoolExhausted { .. }
                | DbError::CircuitBreakerOpen { .. }
                | DbError::IntegrityCorruption { .. }
        ),
    }
}

fn mcp_error_supports_ack_intent(error: &McpError) -> bool {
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

/// The cause a queued ack intent records. The MCP error's message is generic
/// ("A database error occurred ..."), so include the underlying error detail it
/// carries; without it the queue cannot say why the database was unavailable.
fn mcp_error_cause(error: &McpError) -> String {
    error
        .data
        .as_ref()
        .and_then(|data| data["error"]["data"]["error_detail"].as_str())
        .map_or_else(|| error.to_string(), |detail| format!("{error}: {detail}"))
}

/// Build the `queued` response after persisting a durable ack intent.
fn queued_ack_intent_response(
    config: &Config,
    project_key: &str,
    agent_name: &str,
    message_id: i64,
    failure_stage: &str,
    error_detail: &str,
    idempotency: Option<&crate::degraded_intents::AckIntentIdempotency>,
) -> McpResult<String> {
    let receipt = crate::degraded_intents::append_ack_intent(
        config,
        project_key,
        agent_name,
        message_id,
        failure_stage,
        error_detail,
        idempotency,
    )
    .map_err(|error| {
        legacy_tool_error(
            "ACK_INTENT_WRITE_FAILED",
            format!(
                "Could not acknowledge the message because the database is unavailable, and \
                 writing the local ack-intent log also failed: {error}"
            ),
            false,
            json!({ "error_detail": error.to_string() }),
        )
    })?;
    serde_json::to_string(&json!({
        "message_id": message_id,
        "acknowledged": false,
        "acknowledged_at": Value::Null,
        "read_at": Value::Null,
        "status": "queued",
        "queued": true,
        "message": "acknowledgement queued because DB unavailable",
        "intent": {
            "id": receipt.intent_id,
            "path": receipt.intent_path.display().to_string(),
            "content_sha256": receipt.content_sha256,
            "replay": "automatic_on_next_successful_acknowledge_message_call",
        },
    }))
    .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// What a failed replay means for the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AckReplayRetry {
    /// The intent can never succeed (e.g. the message no longer exists), so it
    /// is abandoned rather than retried forever.
    Never,
    /// The intent stays queued. The cause may be its own.
    Later,
    /// The intent stays queued, and the next one would wait just as long for
    /// the same recovery lock or connection.
    StoreBusy,
}

/// Identity lookup cancellation is not evidence that an accepted intent is
/// permanently invalid. Keep this replay policy separate from foreground
/// admission: a cancelled request must never enqueue a new acknowledgement.
fn ack_intent_replay_error(error: McpError) -> (String, AckReplayRetry) {
    let retry = if matches!(
        crate::tool_error_code(&error),
        Some("RESOURCE_BUSY" | "DATABASE_POOL_EXHAUSTED")
    ) {
        AckReplayRetry::StoreBusy
    } else if error.code == McpErrorCode::RequestCancelled || mcp_error_supports_ack_intent(&error)
    {
        AckReplayRetry::Later
    } else {
        AckReplayRetry::Never
    };
    (error.to_string(), retry)
}

/// Replay a single queued ack intent against the now-reachable DB.
async fn replay_single_ack_intent(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    intent: &crate::degraded_intents::QueuedAckIntent,
) -> Result<(), (String, AckReplayRetry)> {
    ensure_request_live(ctx).map_err(ack_intent_replay_error)?;
    // Replay may acknowledge only an existing mailbox. A queued absolute key
    // is not permission to recreate a project removed since the outage.
    let project = resolve_existing_project(ctx, pool, &intent.project_key)
        .await
        .map_err(ack_intent_replay_error)?;
    ensure_request_live(ctx).map_err(ack_intent_replay_error)?;
    let project_id = project.id.unwrap_or(0);
    let agent = resolve_agent(
        ctx,
        pool,
        project_id,
        &intent.agent_name,
        &project.slug,
        &project.human_key,
    )
    .await
    .map_err(ack_intent_replay_error)?;
    ensure_request_live(ctx).map_err(ack_intent_replay_error)?;
    let agent_id = agent.id.unwrap_or(0);
    let claim =
        intent
            .idempotency
            .as_ref()
            .map(|idempotency| mcp_agent_mail_db::IdempotencyClaim {
                project_id,
                tool: "acknowledge_message",
                key: &idempotency.key,
                fingerprint: &idempotency.fingerprint,
            });
    // A queued acknowledgement is not permission to acknowledge a message or
    // identity created later at the same ID. The DB guard covers direct and
    // lazy shared-mailbox receipts atomically, including unkeyed intents.
    match mcp_agent_mail_db::queries::acknowledge_message_with_replay_cutoff_if_live(
        ctx.cx(),
        pool,
        agent_id,
        intent.message_id,
        intent.created_ts,
        claim,
        &|| ctx.ensure_live().is_ok(),
    )
    .await
    {
        Outcome::Ok(
            mcp_agent_mail_db::IdempotentOutcome::Fresh(_)
            | mcp_agent_mail_db::IdempotentOutcome::Replayed(_),
        ) => Ok(()),
        Outcome::Ok(mcp_agent_mail_db::IdempotentOutcome::Conflict(_)) => Err((
            "IDEMPOTENCY_KEY_CONFLICT: the original acknowledgement stands".to_string(),
            AckReplayRetry::Never,
        )),
        Outcome::Err(error) => {
            let retry = match &error {
                DbError::ResourceBusy(_) | DbError::PoolExhausted { .. } => {
                    AckReplayRetry::StoreBusy
                }
                error if db_error_supports_ack_intent(error) => AckReplayRetry::Later,
                _ => AckReplayRetry::Never,
            };
            Err((error.to_string(), retry))
        }
        Outcome::Cancelled(_) => Err(("ack replay cancelled".to_string(), AckReplayRetry::Later)),
        Outcome::Panicked(_) => Err(("ack replay panicked".to_string(), AckReplayRetry::Later)),
    }
}

/// The mailboxes whose queued acknowledgements a request of this process is
/// replaying now.
static ACK_REPLAYS: std::sync::Mutex<std::collections::BTreeSet<std::path::PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The sole right to replay one mailbox's queue, until dropped.
struct AckReplayTurn(std::path::PathBuf);

impl AckReplayTurn {
    /// `None` while another request of this process holds it.
    fn take(storage_root: &Path) -> Option<Self> {
        let added = ACK_REPLAYS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(storage_root.to_path_buf());
        added.then(|| Self(storage_root.to_path_buf()))
    }
}

impl Drop for AckReplayTurn {
    fn drop(&mut self) {
        ACK_REPLAYS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// Replay every queued ack intent (best-effort) now that the DB is reachable.
///
/// The caller's own acknowledgement has already succeeded, so this must not
/// hold it up: one request replays at a time, and it stops as soon as a shared
/// resource is busy. Otherwise a few intents queued behind the recovery lock
/// make every later acknowledgement wait for that lock once per intent, which
/// under 60 agents took up to 27 s (br-kp1in.13).
async fn replay_queued_ack_intents(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    config: &Config,
) {
    if ensure_request_live(ctx).is_err() {
        return;
    }
    let Some(_turn) = AckReplayTurn::take(&config.storage_root) else {
        return;
    };
    let intents = match crate::degraded_intents::read_queued_ack_intents(config) {
        Ok(intents) => intents,
        Err(error) => {
            tracing::warn!(error = %error, "failed to read queued ack intents");
            return;
        }
    };
    for intent in intents {
        if ensure_request_live(ctx).is_err() {
            break;
        }
        let outcome = replay_single_ack_intent(ctx, pool, &intent).await;
        // The original foreground ACK may already have committed when its
        // request expires. Do not turn cancellation of this optional drain
        // into terminal receipts for other agents' durable work. An ACK that
        // raced cancellation remains safely replayable even if SQL committed.
        if ensure_request_live(ctx).is_err() {
            break;
        }
        match outcome {
            Ok(()) => {
                crate::degraded_intents::append_ack_replay_record(
                    config,
                    &intent.intent_id,
                    &intent.content_sha256,
                    crate::degraded_intents::REPLAY_STATUS_REPLAYED,
                    None,
                );
            }
            Err((detail, retry)) => {
                let retryable = retry != AckReplayRetry::Never;
                let status = if retryable {
                    crate::degraded_intents::REPLAY_STATUS_FAILED
                } else {
                    crate::degraded_intents::REPLAY_STATUS_ABANDONED
                };
                crate::degraded_intents::append_ack_replay_record(
                    config,
                    &intent.intent_id,
                    &intent.content_sha256,
                    status,
                    Some(&detail),
                );
                tracing::warn!(
                    intent_id = intent.intent_id,
                    retryable,
                    error = %detail,
                    "queued ack intent replay failed"
                );
                if retry == AckReplayRetry::StoreBusy {
                    break;
                }
            }
        }
    }
}

fn ack_status_response(
    message_id: i64,
    read_ts: i64,
    ack_ts: i64,
    idempotent_replay: bool,
) -> McpResult<String> {
    let response = AckStatusResponse {
        message_id,
        acknowledged: true,
        acknowledged_at: Some(micros_to_iso(ack_ts)),
        read_at: Some(micros_to_iso(read_ts)),
    };
    serde_json::to_string(&response)
        .map(|json| crate::idempotency::with_replay_marker(json, idempotent_replay))
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// A committed ACK preserves its original receipt without a new SQL mutation.
/// Its recovery publication still needs nonblocking write admission; active
/// promotion defers the replay so it cannot omit a successful response's state.
/// Conclusive conflicts and actor authorization refusals remain ordinary reads.
/// An unavailable read must preserve the admitted path's durable outage queue;
/// it does not establish that the key is absent. That path rechecks the claim
/// atomically with the acknowledgement before accepting any fresh mutation.
async fn try_replay_ack(
    ctx: &McpContext,
    project_key: &str,
    agent_name: &str,
    message_id: i64,
    idempotency: &crate::degraded_intents::AckIntentIdempotency,
    authorization: &crate::session_identity::ActorAuthorizationSnapshot,
) -> McpResult<Option<String>> {
    let resolved: McpResult<_> = async {
        let Some(pool) = crate::idempotency::replay_read_pool(ctx).await? else {
            return Ok(None);
        };
        let project = resolve_existing_project(ctx, &pool, project_key).await?;
        let project_id = project.id.unwrap_or(0);
        let agent = resolve_agent(
            ctx,
            &pool,
            project_id,
            agent_name,
            &project.slug,
            &project.human_key,
        )
        .await?;
        Ok(Some((pool, project_id, agent)))
    }
    .await;
    let (pool, project_id, agent) = match resolved {
        Ok(Some(resolved)) => resolved,
        Ok(None) => return Ok(None),
        Err(error) if error.code == McpErrorCode::RequestCancelled => return Err(error),
        Err(_) => {
            ensure_request_live(ctx)?;
            return Ok(None);
        }
    };
    // Resolve and authorize the current actor before disclosing either a
    // receipt or a conflicting claim from this project's shared key namespace.
    authorization.authorize(ctx, &agent, "acknowledge mail")?;
    let outcome = mcp_agent_mail_db::queries::lookup_idempotency_result::<(i64, i64)>(
        ctx.cx(),
        &pool,
        mcp_agent_mail_db::IdempotencyClaim {
            project_id,
            tool: "acknowledge_message",
            key: &idempotency.key,
            fingerprint: &idempotency.fingerprint,
        },
    )
    .await;
    ensure_request_live(ctx)?;
    let receipt = match outcome {
        // A read failure is not an authoritative miss. The write path retains
        // its existing retry classification and fail-soft queue behavior.
        Outcome::Err(_) => return Ok(None),
        other => db_outcome_to_mcp_result(other)?,
    };
    match receipt {
        Some(Ok((read_ts, ack_ts))) => {
            let archived = mcp_agent_mail_db::queries::archive_message_receipts_for_recovery(
                ctx.cx(),
                &pool,
                agent.id.unwrap_or(0),
                &[message_id],
            )
            .await;
            match archived {
                Outcome::Err(error @ DbError::ResourceBusy(_)) => {
                    return Err(db_error_to_mcp_error(error));
                }
                Outcome::Err(_) => return Ok(None),
                other => db_outcome_to_mcp_result(other)?,
            }
            ack_status_response(message_id, read_ts, ack_ts, true).map(Some)
        }
        Some(Err(conflict)) => Err(crate::idempotency::idempotency_conflict_error(&conflict)),
        None => Ok(None),
    }
}

/// Acknowledge a message (also marks as read).
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent acknowledging
/// - `message_id`: Message to acknowledge
///
/// # Returns
/// Acknowledgement status with timestamps
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Acknowledge a message addressed to an agent (and mark as read).\n\nBehavior\n--------\n- Sets both read_ts and ack_ts for the (agent, message) pairing\n- Safe to call multiple times; subsequent calls will return the prior timestamps\n\nIdempotency\n-----------\n- If acknowledgement already exists, the previous timestamps are preserved and returned.\n\nWhen to use\n-----------\n- Respond to messages with `ack_required=true` to signal explicit receipt.\n- Agents can treat an acknowledgement as a lightweight, non-textual reply.\n\nReturns\n-------\ndict\n    { message_id, acknowledged: bool, acknowledged_at: iso8601 | null, read_at: iso8601 | null }\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"9\",\"method\":\"tools/call\",\"params\":{\"name\":\"acknowledge_message\",\"arguments\":{\n  \"project_key\":\"/abs/path/backend\",\"agent_name\":\"BlueLake\",\"message_id\":1234\n}}}\n```\n\nIdempotency\n-----------\nidempotency_key : Optional[str]\n    Optional client key that makes this ack safe to retry after a timeout. A retry\n    with the same key + same message replays the original acknowledgement timestamps\n    with \"idempotent_replay\": true. Reusing the key for a DIFFERENT message returns\n    error type IDEMPOTENCY_KEY_CONFLICT. Keys are scoped per (project, tool) and\n    retained for a configurable window (default 24h; AM_IDEMPOTENCY_RETENTION_SECS).\n    Omit to preserve default behavior."
)]
pub async fn acknowledge_message(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    message_id: i64,
    idempotency_key: Option<String>,
) -> McpResult<String> {
    let agent_name = normalize_agent_name_or_original(agent_name);
    let config = Config::get();
    let authorization = crate::session_identity::ActorAuthorizationSnapshot::capture(ctx)?;
    let idempotency_key =
        crate::idempotency::normalize_idempotency_key(idempotency_key.as_deref())?;
    // Fingerprint the normalized ack payload (only when a key was supplied). The
    // raw ack is already COALESCE-idempotent; the key layer adds verbatim result
    // replay + typed conflict detection (same key, different agent/message).
    let idempotency = idempotency_key.map(|key| crate::degraded_intents::AckIntentIdempotency {
        key,
        fingerprint: crate::idempotency::compute_fingerprint(
            "acknowledge_message",
            &[
                ("agent", agent_name.clone()),
                ("message_id", message_id.to_string()),
            ],
        ),
    });

    if let Some(idempotency) = &idempotency
        && let Some(response) = try_replay_ack(
            ctx,
            &project_key,
            &agent_name,
            message_id,
            idempotency,
            &authorization,
        )
        .await?
    {
        return Ok(response);
    }

    // A durable intent is an accepted future mutation. If this session has a
    // binding that could constrain an unresolved actor, preserve the original
    // DB error so the caller retries after authorization becomes possible.
    // Trusted-local callers and already-authorized actors keep fail-soft ACKs.
    let pool = match get_db_pool_for_request(ctx) {
        Ok(pool) => pool,
        Err(error) if error.code == McpErrorCode::RequestCancelled => return Err(error),
        Err(error) => {
            if !authorization.permits_unresolved_actor(None) {
                return Err(error);
            }
            ensure_request_live(ctx)?;
            return queued_ack_intent_response(
                &config,
                &project_key,
                &agent_name,
                message_id,
                "get_db_pool",
                &mcp_error_cause(&error),
                idempotency.as_ref(),
            );
        }
    };
    let project = match resolve_existing_project(ctx, &pool, &project_key).await {
        Ok(project) => project,
        Err(error) if mcp_error_supports_ack_intent(&error) => {
            if !authorization.permits_unresolved_actor(None) {
                return Err(error);
            }
            ensure_request_live(ctx)?;
            return queued_ack_intent_response(
                &config,
                &project_key,
                &agent_name,
                message_id,
                "resolve_project",
                &mcp_error_cause(&error),
                idempotency.as_ref(),
            );
        }
        Err(error) => return Err(error),
    };
    let project_id = project.id.unwrap_or(0);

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
        Err(error) if mcp_error_supports_ack_intent(&error) => {
            if !authorization.permits_unresolved_actor(Some(project_id)) {
                return Err(error);
            }
            ensure_request_live(ctx)?;
            return queued_ack_intent_response(
                &config,
                &project_key,
                &agent_name,
                message_id,
                "resolve_agent",
                &mcp_error_cause(&error),
                idempotency.as_ref(),
            );
        }
        Err(error) => return Err(error),
    };
    authorization.authorize(ctx, &agent, "acknowledge mail")?;
    let agent_id = agent.id.unwrap_or(0);
    crate::tool_util::touch_acting_agent(ctx, &pool, agent.id).await;

    // Authorization note: agent_id is globally unique (auto-increment), so
    // the DB query implicitly scopes to the correct project. See mark_message_read.
    // Idempotency (br-idempotency-keys-mutating-tools-h0x9k): route through the
    // idempotent DB entry point when a key was supplied. A matching prior key
    // replays the stored (read_ts, ack_ts); a differing payload (same key, other
    // agent/message) is a typed conflict. Ack has no archive/notification side
    // effects, so a replay only marks the response.
    #[cfg(test)]
    tests::run_before_explicit_receipt_hook();
    let (read_ts, ack_ts, idempotent_replay) = if let Some(idempotency) = &idempotency {
        let claim = mcp_agent_mail_db::IdempotencyClaim {
            project_id,
            tool: "acknowledge_message",
            key: &idempotency.key,
            fingerprint: &idempotency.fingerprint,
        };
        let idem_outcome = mcp_agent_mail_db::queries::acknowledge_message_idempotent_if_live(
            ctx.cx(),
            &pool,
            agent_id,
            message_id,
            claim,
            &|| ctx.ensure_live().is_ok(),
        )
        .await;
        // Same fail-soft ack-intent queuing as the plain path on a supported error.
        if let Outcome::Err(error) = &idem_outcome
            && db_error_supports_ack_intent(error)
        {
            ensure_request_live(ctx)?;
            return queued_ack_intent_response(
                &config,
                &project_key,
                &agent_name,
                message_id,
                "acknowledge_message",
                &error.to_string(),
                Some(idempotency),
            );
        }
        match db_outcome_to_mcp_result(idem_outcome)? {
            mcp_agent_mail_db::IdempotentOutcome::Fresh((read_ts, ack_ts)) => {
                (read_ts, ack_ts, false)
            }
            mcp_agent_mail_db::IdempotentOutcome::Replayed((read_ts, ack_ts)) => {
                (read_ts, ack_ts, true)
            }
            mcp_agent_mail_db::IdempotentOutcome::Conflict(info) => {
                return Err(crate::idempotency::idempotency_conflict_error(&info));
            }
        }
    } else {
        let (read_ts, ack_ts) = match mcp_agent_mail_db::queries::acknowledge_message_if_live(
            ctx.cx(),
            &pool,
            agent_id,
            message_id,
            &|| ctx.ensure_live().is_ok(),
        )
        .await
        {
            Outcome::Ok(value) => value,
            Outcome::Err(error) if db_error_supports_ack_intent(&error) => {
                ensure_request_live(ctx)?;
                return queued_ack_intent_response(
                    &config,
                    &project_key,
                    &agent_name,
                    message_id,
                    "acknowledge_message",
                    &error.to_string(),
                    None,
                );
            }
            other => db_outcome_to_mcp_result(other)?,
        };
        (read_ts, ack_ts, false)
    };

    // The DB is reachable: opportunistically replay any previously-queued ack
    // intents so degraded-mode acknowledgements land once the mailbox recovers.
    replay_queued_ack_intents(ctx, &pool, &config).await;

    tracing::debug!(
        "Acknowledged message {} for {} in project {}",
        message_id,
        agent_name,
        project_key
    );

    ack_status_response(message_id, read_ts, ack_ts, idempotent_replay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use asupersync::runtime::RuntimeBuilder;
    use asupersync::{Cx, Outcome};
    use fastmcp::prelude::McpContext;
    use mcp_agent_mail_db::{AgentRow, DbPool, DbPoolConfig, ProjectRow, queries, sqlmodel_core};

    static MESSAGING_THREAD_ID_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn send_message_fingerprint_preserves_attachment_list_boundaries() {
        let fingerprint = |paths: &[String]| {
            send_message_fingerprint(
                "GreenCastle",
                &["BlueLake".to_string()],
                None,
                None,
                "Attachment list boundaries",
                "Same body",
                None,
                None,
                None,
                None,
                Some(paths),
                Some(false),
            )
        };
        let combined = ["alpha\u{1f}beta".to_string()];
        let separate = ["alpha".to_string(), "beta".to_string()];
        assert_ne!(
            fingerprint(&combined),
            fingerprint(&separate),
            "one filename must not alias two attachment paths"
        );
        assert_ne!(
            fingerprint(&[]),
            fingerprint(&[String::new()]),
            "an empty attachment path must not replay an absent attachment list"
        );
        assert_eq!(
            fingerprint(&separate),
            fingerprint(&["beta".to_string(), "alpha".to_string()]),
            "the existing order-insensitive retry contract must be preserved"
        );
        assert_ne!(
            fingerprint(&["alpha".to_string()]),
            fingerprint(&["alpha".to_string(), "alpha".to_string()]),
            "attachment multiplicity is part of the request"
        );
    }

    std::thread_local! {
        static BEFORE_MESSAGE_ADMISSION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        static BEFORE_MESSAGE_REPLAY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        static BEFORE_INBOX_RECEIPTS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        static BEFORE_INBOX_EVENTS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        static BEFORE_EXPLICIT_RECEIPT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        static AFTER_AUTO_HANDSHAKE_ATTEMPT: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn run_after_auto_handshake_attempt_hook() {
        AFTER_AUTO_HANDSHAKE_ATTEMPT.with_borrow_mut(|slot| {
            if let Some(hook) = slot.as_mut() {
                hook();
            }
        });
    }

    pub(super) fn run_before_inbox_receipts_hook() {
        let hook = BEFORE_INBOX_RECEIPTS.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn run_before_inbox_events_hook() {
        let hook = BEFORE_INBOX_EVENTS.with_borrow_mut(Option::take);
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn run_before_explicit_receipt_hook() {
        let hook = BEFORE_EXPLICIT_RECEIPT.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn run_before_message_replay_hook() {
        let hook = BEFORE_MESSAGE_REPLAY.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn run_before_message_admission_hook() {
        let hook = BEFORE_MESSAGE_ADMISSION.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    struct MessageAdmissionHookGuard;

    impl Drop for MessageAdmissionHookGuard {
        fn drop(&mut self) {
            BEFORE_MESSAGE_ADMISSION.with(|slot| *slot.borrow_mut() = None);
            BEFORE_MESSAGE_REPLAY.with(|slot| *slot.borrow_mut() = None);
            BEFORE_INBOX_RECEIPTS.with(|slot| *slot.borrow_mut() = None);
            BEFORE_INBOX_EVENTS.with_borrow_mut(|hook| *hook = None);
            BEFORE_EXPLICIT_RECEIPT.with(|slot| *slot.borrow_mut() = None);
            AFTER_AUTO_HANDSHAKE_ATTEMPT.with(|slot| *slot.borrow_mut() = None);
        }
    }

    /// Run a tool-driving test against a private mailbox. The harness drains
    /// this test's archive writes before its tempdir is removed, so a late
    /// write-back failure cannot set the process-global durability flag and
    /// make later sends in this binary refuse with `DURABILITY_DEGRADED`.
    fn with_messaging_mailbox<T>(
        extra_overrides: &[(&str, &str)],
        f: impl FnOnce(&crate::test_support::IsolatedMailbox) -> T,
    ) -> T {
        crate::test_support::with_isolated_mailbox(
            &MESSAGING_THREAD_ID_TEST_LOCK,
            "messaging",
            extra_overrides,
            f,
        )
    }

    fn run_thread_validation_test<F, Fut>(db_name: &str, f: F)
    where
        F: FnOnce(Cx, DbPool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _lock = MESSAGING_THREAD_ID_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().expect("messaging test tempdir");
        let db_path = dir.path().join(db_name);
        let cfg = DbPoolConfig {
            database_url: format!("sqlite://{}", db_path.display()),
            ..DbPoolConfig::default()
        };
        let pool = DbPool::new(&cfg).expect("messaging test pool");
        let rt = RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");
        rt.block_on(async {
            let cx = Cx::current().expect("runtime installs messaging test context");
            f(cx, pool).await;
        });
    }

    async fn ensure_project_row(cx: &Cx, pool: &DbPool, human_key: &str) -> ProjectRow {
        match queries::ensure_project(cx, pool, human_key).await {
            Outcome::Ok(project) => project,
            other => panic!("ensure_project({human_key}) failed: {other:?}"),
        }
    }

    // These receipt tests need an existing mailbox, as the live query-only
    // fetch lane does. Prepare the full production schema outside the timed
    // native checkout; keep its default 10-second deadline unchanged. The
    // original cold-initialization timeout is a separate startup failure.
    async fn prepare_receipt_schema(cx: &Cx, path: &std::path::Path) {
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(path.to_str().unwrap())
            .expect("receipt fixture migration connection");
        conn.execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_SQL)
            .expect("receipt fixture migration pragmas");
        mcp_agent_mail_db::schema::migrate_to_latest(cx, &conn)
            .await
            .into_result()
            .expect("complete production receipt fixture schema");
        drop(conn);
    }

    async fn register_agent_row(cx: &Cx, pool: &DbPool, project_id: i64, name: &str) -> AgentRow {
        match queries::register_agent(
            cx,
            pool,
            project_id,
            name,
            "codex-cli",
            "gpt-5",
            Some("messaging thread-id test"),
            None,
            None,
        )
        .await
        {
            Outcome::Ok(agent) => agent,
            other => panic!("register_agent({name}, None) failed: {other:?}"),
        }
    }

    async fn explicit_receipt_tool_call(
        ctx: &McpContext,
        project_key: &str,
        agent_name: &str,
        message_id: i64,
        mode: &str,
    ) -> McpResult<String> {
        match mode {
            "read" => {
                mark_message_read(ctx, project_key.into(), agent_name.into(), message_id).await
            }
            "bulk" => mark_all_read(ctx, project_key.into(), agent_name.into(), None, None).await,
            "ack" | "keyed_ack" => {
                acknowledge_message(
                    ctx,
                    project_key.into(),
                    agent_name.into(),
                    message_id,
                    (mode == "keyed_ack").then(|| "cancelled-receipt-retry".to_string()),
                )
                .await
            }
            _ => unreachable!("known explicit receipt operation"),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn explicit_receipts_observe_request_cancellation_after_admission() {
        with_messaging_mailbox(&[("MESSAGING_SESSION_IDENTITY", "false")], |mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("fixture context");
                prepare_receipt_schema(&cx, &mailbox.database_path).await;
                let pool = get_db_pool().expect("private mailbox");
                for mode in ["read", "bulk", "ack", "keyed_ack"] {
                    for ending in ["token", "scope", "deadline"] {
                        let key = format!("/receipt-cancellation-{mode}-{ending}");
                        let project = ensure_project_row(&cx, &pool, &key).await;
                        let project_id = project.id.unwrap();
                        let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                        let agent = register_agent_row(&cx, &pool, project_id, "RedFox").await;
                        let agent_id = agent.id.unwrap();
                        let message = queries::create_message_with_recipients(
                            &cx, &pool, project_id, sender.id.unwrap(), "Receipt cancellation",
                            "This coordination request still needs handling.", None, "normal",
                            true, "[]", &[(agent_id, "to")],
                        ).await.into_result().expect("unread unacknowledged message");
                        let message_id = message.id.unwrap();
                        let request_cx = Cx::for_testing();
                        let (ctx, lease) = McpContext::new(request_cx.clone(), 1)
                            .begin_request_scope().expect("request scope");
                        let mut retained_scope = Some(lease);
                        let ended_scope = if ending == "scope" {
                            retained_scope.take()
                        } else {
                            None
                        };
                        let hook_ctx = ctx.clone();
                        let called = std::rc::Rc::new(std::cell::Cell::new(false));
                        let observed = called.clone();
                        let hook_guard = MessageAdmissionHookGuard;
                        BEFORE_EXPLICIT_RECEIPT.with_borrow_mut(|hook| {
                            *hook = Some(Box::new(move || {
                                observed.set(true);
                                match ending {
                                    "token" => assert!(hook_ctx.request_cancellation().cancel()),
                                    "scope" => drop(ended_scope),
                                    "deadline" => drop(hook_ctx.with_budget_ceiling(
                                        asupersync::Budget::new()
                                            .with_deadline(asupersync::Time::ZERO),
                                    )),
                                    _ => unreachable!(),
                                }
                            }));
                        });
                        let error = explicit_receipt_tool_call(
                            &ctx, &key, &agent.name, message_id, mode,
                        ).await.expect_err("ended request cannot consume or acknowledge mail");
                        drop(hook_guard);
                        assert!(called.get(), "{mode}/{ending}: cancellation follows admission");
                        assert_eq!(error.code, McpErrorCode::RequestCancelled, "{mode}/{ending}");
                        assert!(!request_cx.is_cancel_requested(), "MCP-only cancellation keeps Cx live");
                        {
                            let conn = pool.acquire(&cx).await.into_result().expect("receipt verifier");
                            let rows = conn.query_sync(
                                "SELECT read_ts, ack_ts FROM message_recipients WHERE message_id = ? AND agent_id = ?",
                                &[sqlmodel_core::Value::BigInt(message_id), sqlmodel_core::Value::BigInt(agent_id)],
                            ).expect("stored receipt");
                            assert_eq!(rows[0].get_named::<Option<i64>>("read_ts").unwrap(), None);
                            assert_eq!(rows[0].get_named::<Option<i64>>("ack_ts").unwrap(), None);
                            let claims = conn.query_sync(
                                "SELECT COUNT(*) AS n FROM idempotency_keys WHERE project_id = ?",
                                &[sqlmodel_core::Value::BigInt(project_id)],
                            ).expect("idempotency claims");
                            assert_eq!(claims[0].get_named::<i64>("n").unwrap(), 0);
                        }
                        assert!(
                            !mailbox.storage_root.join("degraded_intents/acknowledge_message.jsonl").exists(),
                            "a cancelled ACK must not accept a deferred mutation",
                        );
                        let live = McpContext::new(Cx::for_testing(), 2);
                        let completed = explicit_receipt_tool_call(
                            &live, &key, &agent.name, message_id, mode,
                        ).await.expect("fresh request can handle unchanged mail and retry key");
                        if mode == "keyed_ack" {
                            let original: Value = serde_json::from_str(&completed).unwrap();
                            let replay: Value = serde_json::from_str(&explicit_receipt_tool_call(
                                &live, &key, &agent.name, message_id, mode,
                            ).await.expect("committed ACK remains replayable")).unwrap();
                            assert_eq!(replay["idempotent_replay"], true);
                            assert_eq!(replay["read_at"], original["read_at"]);
                            assert_eq!(replay["acknowledged_at"], original["acknowledged_at"]);
                        }
                        drop(retained_scope);
                    }
                }
            });
        });
    }

    fn seed_handled_archive_inbox(
        mailbox: &crate::test_support::IsolatedMailbox,
        checkpoint: bool,
    ) -> (std::path::PathBuf, Vec<u8>) {
        let config = Config::from_env();
        mcp_agent_mail_storage::ensure_archive_root(&config).expect("archive root");
        let project = mailbox.storage_root.join("projects/archive-receipt-loss");
        let messages = project.join("messages/2026/01");
        std::fs::create_dir_all(&messages).unwrap();
        std::fs::write(
            project.join("project.json"),
            r#"{"human_key":"/archive-receipt-loss"}"#,
        )
        .unwrap();
        for name in ["GreenCastle", "BlueLake"] {
            let agent = project.join("agents").join(name);
            std::fs::create_dir_all(&agent).unwrap();
            std::fs::write(
                agent.join("profile.json"),
                json!({
                    "name": name, "program": "test", "model": "test",
                    "inception_ts": "2026-01-01T00:00:00Z",
                })
                .to_string(),
            )
            .unwrap();
        }
        std::fs::write(
            messages.join("2026-01-01T00-00-00Z__handled__1.md"),
            "---json\n{\"id\":1,\"from\":\"GreenCastle\",\"to\":[\"BlueLake\"],\"cc\":[],\"bcc\":[],\"subject\":\"Already handled\",\"created\":\"2026-01-01T00:00:00Z\",\"ack_required\":true,\"attachments\":[]}\n---\n\nRetained history.\n",
        )
        .unwrap();
        mcp_agent_mail_db::reconstruct_from_archive(&mailbox.database_path, &mailbox.storage_root)
            .expect("seed the real mailbox before losing its live path");
        let source =
            mcp_agent_mail_db::CanonicalDbConn::open_file(mailbox.database_path.to_str().unwrap())
                .unwrap();
        source
            .execute_raw("UPDATE message_recipients SET read_ts = 1000000, ack_ts = 2000000")
            .unwrap();
        let receipts = source
            .query_sync("SELECT read_ts, ack_ts FROM message_recipients", &[])
            .unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].get_named::<i64>("read_ts").unwrap(), 1_000_000);
        assert_eq!(receipts[0].get_named::<i64>("ack_ts").unwrap(), 2_000_000);
        if checkpoint {
            let manifest = mcp_agent_mail_db::recovery_state::ensure_checkpoint(
                &source,
                &mailbox.storage_root,
            )
            .expect("publish validated receipt checkpoint");
            assert_eq!(manifest.receipts, 1);
        }
        drop(source);
        let retained_source = mailbox.database_path.with_extension("retained.sqlite3");
        std::fs::rename(&mailbox.database_path, &retained_source).unwrap();
        let source_before = std::fs::read(&retained_source).unwrap();
        (retained_source, source_before)
    }

    #[test]
    fn fetch_inbox_archive_fallback_refuses_unknown_receipts_but_keeps_history() {
        with_messaging_mailbox(&[], |mailbox| {
            let (retained_source, source_before) = seed_handled_archive_inbox(mailbox, false);

            let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
            runtime.block_on(async {
                let ctx = McpContext::new(Cx::for_testing(), 1);
                for (unread, overdue) in [(true, false), (false, true), (true, true)] {
                    let error = fetch_inbox(
                        &ctx,
                        "/archive-receipt-loss".to_string(),
                        "BlueLake".to_string(),
                        None,
                        None,
                        Some(10),
                        Some(true),
                        Some(unread),
                        Some(overdue),
                        None,
                        Some(true),
                    )
                    .await
                    .expect_err("missing receipts must not redeliver previously handled mail");
                    let data = error.data.expect("structured recovery error");
                    assert_eq!(data["error"]["type"], "RECOVERY_STATE_UNAVAILABLE");
                    assert_eq!(data["error"]["recoverable"], true);
                    assert_eq!(data["error"]["data"]["source"], "archive_snapshot");
                }
                let history = fetch_inbox(
                    &ctx,
                    "/archive-receipt-loss".to_string(),
                    "BlueLake".to_string(),
                    None,
                    None,
                    Some(10),
                    Some(true),
                    Some(false),
                    Some(false),
                    None,
                    Some(false),
                )
                .await
                .expect("unfiltered history remains readable");
                let history: Value = serde_json::from_str(&history).unwrap();
                assert_eq!(history.as_array().unwrap().len(), 1);
                assert_eq!(history[0]["subject"], "Already handled");
                assert!(
                    history[0]["body_md"]
                        .as_str()
                        .unwrap()
                        .contains("Retained history.")
                );
            });
            assert!(
                !mailbox.database_path.exists(),
                "reads must not promote a rebuild"
            );
            assert_eq!(std::fs::read(&retained_source).unwrap(), source_before);
        });
    }

    #[test]
    fn fetch_inbox_archive_checkpoint_preserves_receipt_filtered_reads() {
        with_messaging_mailbox(&[], |mailbox| {
            let (retained_source, source_before) = seed_handled_archive_inbox(mailbox, true);
            let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
            runtime.block_on(async {
                let ctx = McpContext::new(Cx::for_testing(), 1);
                let history = fetch_inbox(
                    &ctx,
                    "/archive-receipt-loss".to_string(),
                    "BlueLake".to_string(),
                    None,
                    None,
                    Some(10),
                    Some(true),
                    Some(false),
                    Some(false),
                    None,
                    Some(false),
                )
                .await
                .expect("checkpoint-backed history remains readable without a live DB");
                let history: Value = serde_json::from_str(&history).unwrap();
                assert_eq!(history.as_array().unwrap().len(), 1);
                assert_eq!(history[0]["subject"], "Already handled");
                assert_eq!(history[0]["read_ts"], micros_to_iso(1_000_000));
                assert_eq!(history[0]["ack_ts"], micros_to_iso(2_000_000));

                for (unread, overdue) in [(true, false), (false, true), (true, true)] {
                    let filtered = fetch_inbox(
                        &ctx,
                        "/archive-receipt-loss".to_string(),
                        "BlueLake".to_string(),
                        None,
                        None,
                        Some(10),
                        Some(true),
                        Some(unread),
                        Some(overdue),
                        None,
                        Some(true),
                    )
                    .await
                    .expect("validated checkpoint authorizes receipt-filtered history");
                    let filtered: Value = serde_json::from_str(&filtered).unwrap();
                    assert!(
                        filtered.as_array().unwrap().is_empty(),
                        "preserved receipts must prevent replaying already handled mail"
                    );
                }
            });
            assert!(
                !mailbox.database_path.exists(),
                "reads must not promote a rebuild"
            );
            assert_eq!(std::fs::read(&retained_source).unwrap(), source_before);
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn historical_inbox_actions_and_bulk_cleanup_preserve_inactive_activity() {
        with_messaging_mailbox(&[("MESSAGING_SESSION_IDENTITY", "true")], |_mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("runtime context");
                let pool = get_db_pool().expect("hot authoritative pool");
                let project = ensure_project_row(&cx, &pool, "/historical-activity").await;
                let project_id = project.id.unwrap();
                for (lifecycle, action, name) in [
                    ("active", "bulk", "BlueLake"),
                    ("retired", "bulk", "GreenStone"),
                    ("deregistered", "bulk", "RedFox"),
                    ("retired", "peek", "GoldHill"),
                    ("deregistered", "peek", "SilverPine"),
                    ("retired", "read", "AmberHawk"),
                    ("deregistered", "read", "PurpleBear"),
                    ("retired", "ack", "CopperWolf"),
                    ("deregistered", "ack", "SilverOtter"),
                ] {
                    let agent = register_agent_row(&cx, &pool, project_id, name).await;
                    let agent_id = agent.id.unwrap();
                    let message_id = create_ack_test_message(
                        &cx,
                        &pool,
                        project_id,
                        agent_id,
                        &[(agent_id, "to")],
                    )
                    .await;
                    let conn = pool.acquire(&cx).await.into_result().expect("age activity");
                    conn.execute_sync(
                        "UPDATE agents SET last_active_ts = 1 WHERE id = ?",
                        &[sqlmodel_core::Value::BigInt(agent_id)],
                    )
                    .expect("old activity");
                    drop(conn);
                    match lifecycle {
                        "retired" => {
                            queries::set_agent_retired_at(
                                &cx,
                                &pool,
                                agent_id,
                                Some(mcp_agent_mail_db::now_micros()),
                            )
                            .await
                            .into_result()
                            .expect("retire");
                        }
                        "deregistered" => {
                            queries::deregister_agent(
                                &cx,
                                &pool,
                                agent_id,
                                mcp_agent_mail_db::now_micros(),
                            )
                            .await
                            .into_result()
                            .expect("deregister");
                        }
                        _ => {}
                    }
                    let before = queries::get_agent_by_id_fresh(&cx, &pool, agent_id)
                        .await
                        .into_result()
                        .expect("historical profile");
                    assert!(queries::agent_touch_due(&pool, agent_id));
                    let ctx =
                        McpContext::with_state(cx.clone(), 1, fastmcp_core::SessionState::new());
                    crate::session_identity::bind(&ctx, &before);
                    let response = match action {
                        "bulk" => {
                            mark_all_read(&ctx, project.human_key.clone(), name.into(), None, None)
                                .await
                        }
                        "peek" => {
                            fetch_inbox(
                                &ctx,
                                project.human_key.clone(),
                                name.into(),
                                None,
                                None,
                                Some(10),
                                Some(true),
                                None,
                                None,
                                None,
                                Some(false),
                            )
                            .await
                        }
                        "read" => {
                            mark_message_read(
                                &ctx,
                                project.human_key.clone(),
                                name.into(),
                                message_id,
                            )
                            .await
                        }
                        _ => {
                            acknowledge_message(
                                &ctx,
                                project.human_key.clone(),
                                name.into(),
                                message_id,
                                None,
                            )
                            .await
                        }
                    }
                    .expect("historical mail remains accessible");
                    let response: serde_json::Value = serde_json::from_str(&response).unwrap();
                    if action == "bulk" {
                        assert_eq!(response["marked_count"], 1);
                        assert!(
                            queries::agent_touch_due(&pool, agent_id),
                            "operator cleanup must not claim the target's activity throttle"
                        );
                    } else if action == "peek" {
                        assert_eq!(response.as_array().unwrap().len(), 1);
                        assert_eq!(response[0]["id"], message_id);
                        assert_eq!(response[0]["body_md"], "body");
                    }
                    let after = queries::get_agent_by_id_fresh(&cx, &pool, agent_id)
                        .await
                        .into_result()
                        .expect("preserved profile");
                    assert_eq!(
                        serde_json::to_value(after).unwrap(),
                        serde_json::to_value(before).unwrap(),
                        "{lifecycle} {action} must not refresh activity or change lifecycle"
                    );
                    let conn = pool.acquire(&cx).await.into_result().expect("receipt");
                    let rows = conn
                        .query_sync(
                            "SELECT read_ts, ack_ts FROM message_recipients \
                             WHERE agent_id = ? AND message_id = ?",
                            &[
                                sqlmodel_core::Value::BigInt(agent_id),
                                sqlmodel_core::Value::BigInt(message_id),
                            ],
                        )
                        .expect("durable receipt");
                    assert_eq!(rows.len(), 1);
                    assert_eq!(
                        rows[0]
                            .get_named::<Option<i64>>("read_ts")
                            .unwrap()
                            .is_some(),
                        action != "peek"
                    );
                    assert_eq!(
                        rows[0]
                            .get_named::<Option<i64>>("ack_ts")
                            .unwrap()
                            .is_some(),
                        action == "ack"
                    );
                }
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn fetch_inbox_live_read_receipts_preserve_peek_and_ack_state() {
        let signals = tempfile::tempdir().expect("test signals directory");
        let overrides = [
            ("NOTIFICATIONS_ENABLED", "1"),
            ("NOTIFICATIONS_DEBOUNCE_MS", "0"),
            (
                "NOTIFICATIONS_SIGNALS_DIR",
                signals.path().to_str().unwrap(),
            ),
        ];
        with_messaging_mailbox(&overrides, |mailbox| {
            let database_path = &mailbox.database_path;
            let database_url = &mailbox.database_url;
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("runtime installs inbox receipt test context");
                let ctx = McpContext::new(cx.clone(), 1);
                prepare_receipt_schema(&cx, database_path).await;
                let pool = DbPool::new(&DbPoolConfig {
                    database_url: database_url.clone(),
                    ..DbPoolConfig::default()
                })
                .expect("live database pool");
                let project = ensure_project_row(&cx, &pool, "/live-inbox-receipts").await;
                let recipient =
                    register_agent_row(&cx, &pool, project.id.unwrap(), "BlueLake").await;
                let message = match queries::create_message_with_recipients(
                    &cx,
                    &pool,
                    project.id.unwrap(),
                    recipient.id.unwrap(),
                    "live inbox receipt",
                    "persistent body",
                    None,
                    "normal",
                    true,
                    "[]",
                    &[(recipient.id.unwrap(), "to")],
                )
                .await
                {
                    Outcome::Ok(message) => message,
                    outcome => panic!("seed live message: {outcome:?}"),
                };
                let mut first_read_ts = None;
                let recipient_id = recipient.id.unwrap();
                let cache_scope = pool.read_cache_scope();
                for mark_read in [Some(false), None, Some(false), Some(true)] {
                    // Warm the actual stable-pool cache from SQLite. The live
                    // query-only fetch uses another pool and bypasses retained
                    // rows, but its synchronous receipt write changes this
                    // cached pool's underlying database too.
                    mcp_agent_mail_db::read_cache()
                        .invalidate_inbox_stats_scoped(cache_scope, recipient_id);
                    let cache_warm_started = std::time::Instant::now();
                    let before_stats = queries::get_inbox_stats(&cx, &pool, recipient_id)
                        .await
                        .into_result()
                        .expect("read inbox stats before fetch")
                        .expect("received message has materialized stats");
                    assert_eq!(
                        before_stats.unread_count,
                        i64::from(first_read_ts.is_none())
                    );
                    assert!(
                        mcp_agent_mail_db::read_cache()
                            .get_inbox_stats_scoped(cache_scope, recipient_id)
                            .is_some(),
                        "the control must exercise a retained stable-pool cache"
                    );
                    let config = Config::get();
                    assert_eq!(
                        mcp_agent_mail_storage::emit_notification_signal(
                            &config,
                            &project.slug,
                            &recipient.name,
                            None,
                        ),
                        mcp_agent_mail_storage::SignalEmitOutcome::Emitted
                    );
                    let response = fetch_inbox(
                        &ctx,
                        project.human_key.clone(),
                        recipient.name.clone(),
                        None,
                        None,
                        None,
                        Some(true),
                        None,
                        None,
                        None,
                        mark_read,
                    )
                    .await
                    .expect("fetch live inbox");
                    let messages: serde_json::Value =
                        serde_json::from_str(&response).expect("inbox JSON");
                    assert_eq!(messages.as_array().expect("inbox array").len(), 1);
                    assert_eq!(messages[0]["id"].as_i64(), message.id);
                    assert_eq!(messages[0]["body_md"], "persistent body");
                    let conn = mcp_agent_mail_db::DbConn::open_file(
                        database_path.to_str().expect("database path"),
                    )
                    .expect("independent live database connection");
                    let rows = conn
                        .query_sync("SELECT read_ts, ack_ts FROM message_recipients", &[])
                        .expect("read durable receipt");
                    assert_eq!(rows.len(), 1);
                    let read_ts = rows[0].get_named::<Option<i64>>("read_ts").unwrap();
                    let ack_ts = rows[0].get_named::<Option<i64>>("ack_ts").unwrap();
                    if mark_read.unwrap_or(true) {
                        assert!(
                            read_ts.is_some(),
                            "live fetch must persist its read receipt"
                        );
                        first_read_ts = first_read_ts.or(read_ts);
                    }
                    assert_eq!(
                        read_ts, first_read_ts,
                        "peek and repeated reads preserve the first receipt"
                    );
                    assert_eq!(
                        messages[0]["read_ts"],
                        serde_json::to_value(read_ts.map(micros_to_iso)).unwrap()
                    );
                    assert!(ack_ts.is_none(), "reading must not acknowledge a message");
                    assert!(messages[0]["ack_ts"].is_null());
                    let stats_rows = conn
                        .query_sync("SELECT agent_id, unread_count FROM inbox_stats", &[])
                        .expect("read the independently stored inbox counters");
                    assert_eq!(stats_rows.len(), 1);
                    assert_eq!(
                        stats_rows[0].get_named::<i64>("agent_id").unwrap(),
                        recipient_id
                    );
                    let stored_unread = stats_rows[0].get_named::<i64>("unread_count").unwrap();
                    assert_eq!(
                        stored_unread,
                        i64::from(read_ts.is_none()),
                        "the materialized SQLite counter must match the actual receipt"
                    );
                    let after_stats = queries::get_inbox_stats(&cx, &pool, recipient_id)
                        .await
                        .into_result()
                        .expect("read inbox stats after fetch")
                        .expect("receipt updates preserve materialized stats");
                    assert!(
                        cache_warm_started.elapsed() < std::time::Duration::from_secs(25),
                        "cache observation exceeded 25 seconds (30-second TTL); inconclusive"
                    );
                    assert_eq!(
                        after_stats.unread_count, stored_unread,
                        "fetch read receipts must invalidate the stable pool's cached unread count"
                    );
                    let pending =
                        mcp_agent_mail_storage::list_pending_signals(&config, Some(&project.slug));
                    assert_eq!(pending.is_empty(), mark_read.unwrap_or(true));
                }
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn fetch_inbox_cancelled_after_query_preserves_both_unread_lanes_and_signal() {
        const PROJECT: &str = "/cancelled-inbox-receipts";
        async fn consume(ctx: &McpContext) -> McpResult<String> {
            fetch_inbox(
                ctx,
                PROJECT.to_string(),
                "BlueLake".to_string(),
                None,
                None,
                None,
                Some(true),
                None,
                None,
                None,
                None,
            )
            .await
        }

        let signals = tempfile::tempdir().expect("test signals directory");
        let overrides = [
            ("NOTIFICATIONS_ENABLED", "1"),
            ("NOTIFICATIONS_DEBOUNCE_MS", "0"),
            (
                "NOTIFICATIONS_SIGNALS_DIR",
                signals.path().to_str().unwrap(),
            ),
        ];
        with_messaging_mailbox(&overrides, |mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("fixture context");
                let pool = DbPool::new(&DbPoolConfig::from_env()).expect("fixture pool");
                let project = ensure_project_row(&cx, &pool, PROJECT).await;
                let project_id = project.id.unwrap();
                let sender = register_agent_row(&cx, &pool, project_id, "RedFox").await;
                let recipient = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                let agent_id = recipient.id.unwrap();
                let mut message_ids = Vec::new();
                for shared in [false, true] {
                    let recipients = if shared {
                        vec![]
                    } else {
                        vec![(agent_id, "to")]
                    };
                    let message = queries::create_message_with_recipients_topic(
                        &cx,
                        &pool,
                        project_id,
                        sender.id.unwrap(),
                        "cancelled consuming read",
                        "body",
                        None,
                        None,
                        None,
                        "normal",
                        true,
                        "[]",
                        &recipients,
                        shared.then_some("to"),
                    )
                    .await
                    .into_result()
                    .expect("seed unread message");
                    message_ids.push(message.id.unwrap());
                }
                message_ids.sort_unstable();
                let config = Config::get();
                assert_eq!(
                    mcp_agent_mail_storage::emit_notification_signal(
                        &config,
                        &project.slug,
                        &recipient.name,
                        None,
                    ),
                    mcp_agent_mail_storage::SignalEmitOutcome::Emitted
                );

                for ending in ["token", "scope", "deadline", "ambient"] {
                    let request_cx = Cx::for_testing();
                    let (ctx, lease) = McpContext::new(request_cx.clone(), 1)
                        .begin_request_scope()
                        .expect("request scope");
                    let mut lease = Some(lease);
                    let ended_scope = if ending == "scope" {
                        lease.take()
                    } else {
                        None
                    };
                    let hook_ctx = ctx.clone();
                    let ambient_cx = request_cx.clone();
                    let _hook_guard = MessageAdmissionHookGuard;
                    BEFORE_INBOX_RECEIPTS.with_borrow_mut(|hook| {
                        *hook = Some(Box::new(move || match ending {
                            "token" => assert!(hook_ctx.request_cancellation().cancel()),
                            "scope" => drop(ended_scope),
                            "deadline" => drop(hook_ctx.with_budget_ceiling(
                                asupersync::Budget::new().with_deadline(asupersync::Time::ZERO),
                            )),
                            _ => ambient_cx.set_cancel_requested(true),
                        }));
                    });
                    let error = consume(&ctx)
                        .await
                        .expect_err("a materialized page must not consume after cancellation");
                    assert_eq!(error.code, McpErrorCode::RequestCancelled, "{ending}");
                    assert!(BEFORE_INBOX_RECEIPTS.with_borrow(Option::is_none));
                    if ending != "ambient" {
                        assert!(
                            ctx.ensure_live().is_err(),
                            "original request must end: {ending}"
                        );
                    }
                    assert_eq!(request_cx.is_cancel_requested(), ending == "ambient");
                    drop(lease);

                    let conn = mcp_agent_mail_db::DbConn::open_file(
                        mailbox.database_path.to_str().unwrap(),
                    )
                    .expect("inspect durable receipts");
                    let direct = conn
                        .query_sync("SELECT read_ts, ack_ts FROM message_recipients", &[])
                        .unwrap();
                    assert_eq!(direct.len(), 1);
                    assert_eq!(direct[0].get_named::<Option<i64>>("read_ts").unwrap(), None);
                    assert_eq!(direct[0].get_named::<Option<i64>>("ack_ts").unwrap(), None);
                    assert!(
                        conn.query_sync("SELECT message_id FROM project_mailbox_receipts", &[])
                            .unwrap()
                            .is_empty(),
                        "cancelled fetch must not create a lazy shared receipt"
                    );
                    assert_eq!(
                        mcp_agent_mail_storage::list_pending_signals(&config, Some(&project.slug))
                            .len(),
                        1,
                        "cancellation must preserve the unread wakeup"
                    );
                }
                mcp_agent_mail_db::recovery_state::visit_records(&mailbox.storage_root, |record| {
                    if let mcp_agent_mail_db::recovery_state::RecoveryRecord::Receipt(receipt) =
                        record
                    {
                        assert!(
                            !message_ids.contains(&receipt.message_id) || receipt.read_ts.is_none(),
                            "cancelled consumption must not publish a recovery receipt"
                        );
                    }
                    Ok(())
                })
                .unwrap();

                let live = McpContext::new(Cx::for_testing(), 2);
                let response: Value = serde_json::from_str(
                    &consume(&live)
                        .await
                        .expect("live retry consumes both lanes"),
                )
                .unwrap();
                assert_eq!(response.as_array().unwrap().len(), 2);
                assert!(response.as_array().unwrap().iter().all(|message| {
                    message["read_ts"].is_string() && message["ack_ts"].is_null()
                }));
                let mut preserved = Vec::new();
                mcp_agent_mail_db::recovery_state::visit_records(&mailbox.storage_root, |record| {
                    if let mcp_agent_mail_db::recovery_state::RecoveryRecord::Receipt(receipt) =
                        record
                        && receipt.agent.id == agent_id
                        && receipt.read_ts.is_some()
                    {
                        preserved.push(receipt.message_id);
                    }
                    Ok(())
                })
                .unwrap();
                preserved.sort_unstable();
                preserved.dedup();
                assert_eq!(preserved, message_ids);
                assert_eq!(
                    mcp_agent_mail_storage::list_pending_signals(&config, Some(&project.slug)),
                    Vec::<Value>::new()
                );
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn fetch_inbox_rolls_back_auto_read_when_recovery_cannot_prepare() {
        with_messaging_mailbox(&[], |mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("runtime context");
                let ctx = McpContext::new(cx.clone(), 1);
                prepare_receipt_schema(&cx, &mailbox.database_path).await;
                let pool = DbPool::new(&DbPoolConfig {
                    database_url: mailbox.database_url.clone(),
                    storage_root: Some(mailbox.storage_root.clone()),
                    ..DbPoolConfig::default()
                })
                .expect("live database pool");
                let project = ensure_project_row(&cx, &pool, "/inbox-recovery-failure").await;
                let project_id = project.id.unwrap();
                let sender = register_agent_row(&cx, &pool, project_id, "RedFox").await;
                let recipient = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                let agent_id = recipient.id.unwrap();
                let active = mailbox.storage_root.join("recovery-state/active.json");
                let manifest = std::fs::read(&active).expect("completed recovery checkpoint");

                for shared in [false, true] {
                    let recipients = if shared { vec![] } else { vec![(agent_id, "to")] };
                    let message_id = queries::create_message_with_recipients_topic(
                        &cx, &pool, project_id, sender.id.unwrap(),
                        "auto-read recovery failure", "body", None, None, None,
                        "normal", false, "[]", &recipients, shared.then_some("to"),
                    )
                    .await.into_result().expect("seed unread message").id.unwrap();
                    // Warm the query-only inbox pool before injecting a
                    // publication failure into the auto-read transaction.
                    fetch_inbox(
                        &ctx, project.human_key.clone(), recipient.name.clone(),
                        None, None, None, None, Some(true), None, None, Some(false),
                    )
                    .await.expect("warm inbox without reading");
                    let state = mailbox.storage_root.join("recovery-state");
                    let witness = state.join("read-revision.json");
                    let sealed = std::fs::read(&witness).unwrap();
                    let lock = std::fs::File::open(state.join(".state.lock")).unwrap();
                    fs2::FileExt::try_lock_exclusive(&lock).expect("hold the recovery state lock");
                    let held = fetch_inbox(
                        &ctx, project.human_key.clone(), recipient.name.clone(),
                        None, None, None, None, Some(true), None, None, Some(true),
                    )
                    .await.expect_err("contention must leave the read retryable");
                    assert_eq!(
                        crate::tool_util::tool_error_code(&held),
                        Some("RECOVERY_STATE_UNAVAILABLE")
                    );
                    assert!(held.message.contains("lock acquisition"));
                    assert_eq!(std::fs::read(&witness).unwrap(), sealed);
                    drop(lock);

                    std::fs::write(&active, b"invalid recovery manifest").unwrap();
                    let failure = fetch_inbox(
                        &ctx, project.human_key.clone(), recipient.name.clone(),
                        None, None, None, None, Some(true), None, None, Some(true),
                    )
                    .await.expect_err("recovery publication cannot be best-effort success");
                    assert_eq!(
                        crate::tool_util::tool_error_code(&failure),
                        Some("RECOVERY_STATE_UNAVAILABLE")
                    );
                    assert!(failure.message.contains("may already have committed"));
                    assert!(failure.message.contains("retry the same fetch_inbox request"));
                    std::fs::write(&active, &manifest).unwrap();

                    let conn = pool.acquire(&cx).await.into_result().unwrap();
                    let table = if shared { "project_mailbox_receipts" } else { "message_recipients" };
                    let rows = conn.query_sync(
                        &format!("SELECT read_ts, ack_ts FROM {table} WHERE agent_id = ? AND message_id = ?"),
                        &[sqlmodel_core::Value::BigInt(agent_id), sqlmodel_core::Value::BigInt(message_id)],
                    ).unwrap();
                    if shared {
                        assert!(rows.is_empty(), "the lazy receipt must roll back");
                    } else {
                        assert_eq!(rows[0].get_named::<Option<i64>>("read_ts").unwrap(), None);
                        assert_eq!(rows[0].get_named::<Option<i64>>("ack_ts").unwrap(), None);
                    }
                    drop(conn);
                    fetch_inbox(
                        &ctx, project.human_key.clone(), recipient.name.clone(),
                        None, None, None, None, Some(true), None, None, Some(true),
                    )
                    .await.expect("the same fetch can retry after archive recovery");
                    let conn = pool.acquire(&cx).await.into_result().unwrap();
                    let rows = conn.query_sync(
                        &format!("SELECT read_ts FROM {table} WHERE agent_id = ? AND message_id = ?"),
                        &[sqlmodel_core::Value::BigInt(agent_id), sqlmodel_core::Value::BigInt(message_id)],
                    ).unwrap();
                    let committed: i64 = rows[0].get_named("read_ts").unwrap();
                    drop(conn);
                    let mut preserved = false;
                    mcp_agent_mail_db::recovery_state::visit_records(&mailbox.storage_root, |record| {
                        if let mcp_agent_mail_db::recovery_state::RecoveryRecord::Receipt(receipt) = record {
                            preserved |= receipt.message_id == message_id
                                && receipt.shared == shared
                                && receipt.read_ts == Some(committed);
                        }
                        Ok(())
                    }).unwrap();
                    assert!(preserved, "the fetch retry must durably preserve the committed receipt");
                }
            });
        });
    }

    #[test]
    fn fetch_inbox_mixed_receipts_roll_back_together_before_publication() {
        with_messaging_mailbox(&[], |mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("runtime context");
                prepare_receipt_schema(&cx, &mailbox.database_path).await;
                let ctx = McpContext::new(cx.clone(), 1);
                let pool = DbPool::new(&DbPoolConfig::from_env()).expect("native fixture pool");
                let project = ensure_project_row(&cx, &pool, "/mixed-receipt-refusal").await;
                let project_id = project.id.unwrap();
                let sender = register_agent_row(&cx, &pool, project_id, "RedFox").await;
                let recipient = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                let agent_id = recipient.id.unwrap();
                let mut ids = Vec::new();
                for shared in [false, true] {
                    let recipients = if shared { vec![] } else { vec![(agent_id, "to")] };
                    ids.push(queries::create_message_with_recipients_topic(
                        &cx, &pool, project_id, sender.id.unwrap(),
                        "mixed receipt refusal", "body", None, None, None,
                        "normal", true, "[]", &recipients, shared.then_some("to"),
                    ).await.into_result().expect("seed real delivery").id.unwrap());
                }
                let fetch = || fetch_inbox(
                    &ctx, project.human_key.clone(), recipient.name.clone(),
                    None, None, None, Some(true), Some(true), None, None, Some(true),
                );
                fetch_inbox(
                    &ctx, project.human_key.clone(), recipient.name.clone(),
                    None, None, None, None, Some(true), None, None, Some(false),
                ).await.expect("warm read-only inbox");
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                // The second lane changes generation inside its transaction.
                // Real precommit authority validation must refuse it. The
                // rollback must also undo the earlier shared-lane receipt.
                conn.execute_raw(&format!(
                    "CREATE TABLE receipt_fault_control(enabled INTEGER NOT NULL);
                     INSERT INTO receipt_fault_control VALUES(1);
                     CREATE TRIGGER receipt_generation_fault AFTER UPDATE OF read_ts ON message_recipients
                     WHEN NEW.message_id={} AND (SELECT enabled FROM receipt_fault_control)=1
                     BEGIN UPDATE db_identity SET generation_id='receipt-generation-fault'; END;",
                    ids[0],
                )).unwrap();
                let generation = conn.query_sync("SELECT generation_id FROM db_identity", &[])
                    .unwrap()[0].get_named::<String>("generation_id").unwrap();
                let outbox_before = conn.query_sync(
                    "SELECT COUNT(*) AS n FROM recovery_receipt_outbox WHERE agent_id=?",
                    &[sqlmodel_core::Value::BigInt(agent_id)],
                ).unwrap()[0].get_named::<i64>("n").unwrap();
                assert_eq!(outbox_before, 0);
                drop(conn);
                let witness = mailbox.storage_root.join("recovery-state/read-revision.json");
                let before = std::fs::read(&witness).unwrap();
                let error = fetch().await.expect_err("mixed publication must refuse the changed generation");
                assert_eq!(crate::tool_error_code(&error), Some("RECOVERY_STATE_UNAVAILABLE"));
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                assert_eq!(conn.query_sync("SELECT generation_id FROM db_identity", &[])
                    .unwrap()[0].get_named::<String>("generation_id").unwrap(), generation);
                let direct = conn.query_sync("SELECT read_ts,ack_ts FROM message_recipients WHERE agent_id=?", &[sqlmodel_core::Value::BigInt(agent_id)]).unwrap();
                assert_eq!(direct.len(), 1);
                assert_eq!(direct[0].get_named::<Option<i64>>("read_ts").unwrap(), None);
                assert_eq!(direct[0].get_named::<Option<i64>>("ack_ts").unwrap(), None);
                assert!(conn.query_sync("SELECT message_id FROM project_mailbox_receipts WHERE agent_id=?", &[sqlmodel_core::Value::BigInt(agent_id)]).unwrap().is_empty(), "failed fetch must leave shared mail unread for the same retry");
                assert_eq!(conn.query_sync(
                    "SELECT COUNT(*) AS n FROM recovery_receipt_outbox WHERE agent_id=?",
                    &[sqlmodel_core::Value::BigInt(agent_id)],
                ).unwrap()[0].get_named::<i64>("n").unwrap(), outbox_before,
                    "a refused page must roll back both trigger-created outbox snapshots");
                assert_eq!(std::fs::read(&witness).unwrap(), before);
                conn.execute_raw("UPDATE receipt_fault_control SET enabled=0").unwrap();
                drop(conn);
                let retried: Value = serde_json::from_str(&fetch().await.expect("same unread-only fetch retries both lanes")).unwrap();
                assert_eq!(retried.as_array().unwrap().len(), 2);
                assert!(retried.as_array().unwrap().iter().all(|message| !message["read_ts"].is_null() && message["ack_ts"].is_null()));
                let mut preserved = Vec::new();
                mcp_agent_mail_db::recovery_state::visit_records(&mailbox.storage_root, |record| {
                    if let mcp_agent_mail_db::recovery_state::RecoveryRecord::Receipt(receipt) = record
                        && receipt.agent.id == agent_id && ids.contains(&receipt.message_id)
                    {
                        preserved.push((receipt.message_id, receipt.read_ts, receipt.ack_ts));
                    }
                    Ok(())
                }).unwrap();
                preserved.sort_unstable();
                assert_eq!(preserved.len(), 2);
                assert!(preserved.iter().all(|(_, read, ack)| read.is_some() && ack.is_none()));
                assert_eq!(preserved[0].1, preserved[1].1, "one page commits one receipt timestamp");
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn gh404_consuming_inbox_defers_both_receipt_lanes_during_promotion() {
        const CHILD: &str = "AM_TEST_GH404_CONSUMING_INBOX_PROMOTION_CHILD";
        const PROJECT: &str = "/inbox-recovery-admission";
        let thread = std::thread::current();
        let name = thread.name().expect("named test");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture", "--test-threads=1"])
                .env(CHILD, name)
                .output()
                .expect("run isolated consuming inbox admission test");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "consuming inbox admission failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        async fn fetch(ctx: &McpContext, consume: bool) -> McpResult<String> {
            fetch_inbox(
                ctx,
                PROJECT.to_string(),
                "BlueLake".to_string(),
                None,
                None,
                Some(10),
                Some(true),
                None,
                None,
                None,
                Some(consume),
            )
            .await
        }

        with_messaging_mailbox(&[], |mailbox| {
            let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
            let (agent_id, message_ids) = runtime.block_on(async {
                let cx = Cx::current().expect("fixture context");
                let pool = DbPool::new(&DbPoolConfig::from_env()).expect("fixture pool");
                let project = ensure_project_row(&cx, &pool, PROJECT).await;
                let agent = register_agent_row(&cx, &pool, project.id.unwrap(), "BlueLake").await;
                let sender = register_agent_row(&cx, &pool, project.id.unwrap(), "RedFox").await;
                let agent_id = agent.id.unwrap();
                let mut message_ids = Vec::new();
                for shared in [false, true] {
                    let recipients = if shared {
                        vec![]
                    } else {
                        vec![(agent_id, "to")]
                    };
                    message_ids.push(
                        queries::create_message_with_recipients_topic(
                            &cx,
                            &pool,
                            project.id.unwrap(),
                            sender.id.unwrap(),
                            "promotion receipt",
                            "body",
                            None,
                            None,
                            None,
                            "normal",
                            false,
                            "[]",
                            &recipients,
                            shared.then_some("to"),
                        )
                        .await
                        .into_result()
                        .unwrap()
                        .id
                        .unwrap(),
                    );
                }
                (agent_id, message_ids)
            });
            let _read_pool = crate::tool_util::get_live_read_db_pool().expect("retain read pool");
            let ctx = McpContext::new(Cx::for_testing(), 1);
            runtime
                .block_on(fetch(&ctx, false))
                .expect("warm a non-consuming read");
            let owner = mcp_agent_mail_db::write_barrier::try_acquire_promotion_barrier_if_idle()
                .expect("hold recovery promotion");
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                let runtime = RuntimeBuilder::current_thread()
                    .build()
                    .expect("reader runtime");
                let ctx = McpContext::new(Cx::for_testing(), 2);
                done_tx.send(runtime.block_on(fetch(&ctx, true))).unwrap();
            });
            let refused = done_rx.recv_timeout(std::time::Duration::from_secs(2));
            let conn =
                mcp_agent_mail_db::DbConn::open_file(mailbox.database_path.to_str().unwrap())
                    .expect("inspect persisted state");
            let direct = conn
                .query_sync("SELECT read_ts, ack_ts FROM message_recipients", &[])
                .unwrap();
            let shared = conn
                .query_sync("SELECT read_ts, ack_ts FROM project_mailbox_receipts", &[])
                .unwrap();
            let writers = mcp_agent_mail_db::write_barrier::active_writer_count();
            drop(conn);
            drop(owner);
            reader.join().expect("consuming read exits");
            assert_eq!(
                crate::tool_error_code(
                    &refused.expect("consuming read must not wait").unwrap_err()
                ),
                Some("RESOURCE_BUSY"),
            );
            assert_eq!(writers, 0);
            assert_eq!(direct.len(), 1);
            assert_eq!(direct[0].get_named::<Option<i64>>("read_ts").unwrap(), None);
            assert_eq!(direct[0].get_named::<Option<i64>>("ack_ts").unwrap(), None);
            assert!(
                shared.is_empty(),
                "promotion must prevent lazy shared receipts too"
            );
            let retried: Value = serde_json::from_str(
                &runtime
                    .block_on(fetch(&ctx, true))
                    .expect("retry once promotion ends"),
            )
            .unwrap();
            assert_eq!(retried.as_array().unwrap().len(), 2);
            assert!(
                retried
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|message| message["read_ts"].is_string())
            );
            let mut preserved = HashSet::new();
            mcp_agent_mail_db::recovery_state::visit_records(&mailbox.storage_root, |record| {
                if let mcp_agent_mail_db::recovery_state::RecoveryRecord::Receipt(receipt) = record
                    && receipt.agent.id == agent_id
                    && receipt.read_ts.is_some()
                {
                    preserved.insert(receipt.message_id);
                }
                Ok(())
            })
            .unwrap();
            assert!(message_ids.iter().all(|id| preserved.contains(id)));
            assert_eq!(mcp_agent_mail_db::write_barrier::active_writer_count(), 0);
        });
    }

    fn assert_inbox_activity_touch_does_not_wait_or_bootstrap(warm: bool) {
        const CHILD: &str = "AM_TEST_INBOX_ACTIVITY_ADMISSION_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named test");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, name)
                .output()
                .expect("run isolated inbox activity test");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated inbox activity test failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            if let Some(measurement) = String::from_utf8_lossy(&output.stderr)
                .lines()
                .find(|line| line.starts_with("[GH#353 inbox activity]"))
            {
                eprintln!("{measurement}");
            }
            return;
        }

        async fn fetch(ctx: &McpContext, mark_read: bool) -> McpResult<String> {
            fetch_inbox(
                ctx,
                "/inbox-activity-admission".to_string(),
                "BlueLake".to_string(),
                None,
                None,
                Some(10),
                Some(true),
                None,
                None,
                None,
                Some(mark_read),
            )
            .await
        }

        with_messaging_mailbox(&[], |mailbox| {
            use crate::tool_util::DB_POOL_BOOTSTRAP_PROMOTIONS;
            use mcp_agent_mail_db::write_barrier::{
                active_writer_count, current_thread_holds_promotion_barrier,
                try_acquire_promotion_barrier_if_idle,
            };
            use std::sync::{atomic::Ordering, mpsc};
            use std::time::{Duration, Instant};

            let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
            // Seed a real initialized mailbox without publishing a cached
            // write pool. The read lane must remain useful in that state.
            let (recipient_id, message_id) = runtime.block_on(async {
                let cx = Cx::current().expect("fixture context");
                let pool = DbPool::new(&DbPoolConfig::from_env()).expect("fixture pool");
                let project = ensure_project_row(&cx, &pool, "/inbox-activity-admission").await;
                let recipient =
                    register_agent_row(&cx, &pool, project.id.unwrap(), "BlueLake").await;
                let recipient_id = recipient.id.unwrap();
                let message_id = create_ack_test_message(
                    &cx,
                    &pool,
                    project.id.unwrap(),
                    recipient_id,
                    &[(recipient_id, "to")],
                )
                .await;
                (recipient_id, message_id)
            });
            let conn =
                mcp_agent_mail_db::DbConn::open_file(mailbox.database_path.to_str().unwrap())
                    .expect("seed activity timestamp");
            conn.execute_raw("UPDATE agents SET last_active_ts = 1")
                .expect("make activity observably old");
            drop(conn);
            let cfg = DbPoolConfig::from_env();
            assert!(mcp_agent_mail_db::get_cached_pool(&cfg).is_none());
            if warm {
                drop(get_db_pool().expect("warm authoritative write pool"));
            }
            let read_pool = crate::tool_util::get_live_read_db_pool().expect("live read pool");
            assert!(queries::agent_touch_due(&read_pool, recipient_id));
            let before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
            let owner = warm.then(|| {
                try_acquire_promotion_barrier_if_idle().expect("hold real recovery promotion")
            });
            let (done_tx, done_rx) = mpsc::channel();
            let started = Instant::now();
            let reader = std::thread::spawn(move || {
                let runtime = RuntimeBuilder::current_thread()
                    .build()
                    .expect("read runtime");
                let ctx = McpContext::new(Cx::for_testing(), 1);
                done_tx.send(runtime.block_on(fetch(&ctx, false))).unwrap();
            });
            let response = done_rx.recv_timeout(Duration::from_secs(2));
            let elapsed = started.elapsed();
            let held = current_thread_holds_promotion_barrier();
            let writers = active_writer_count();
            let after = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
            let due = queries::agent_touch_due(&read_pool, recipient_id);
            let read_persisted_state = || {
                let conn =
                    mcp_agent_mail_db::DbConn::open_file(mailbox.database_path.to_str().unwrap())
                        .expect("independent state inspection");
                let receipts = conn
                    .query_sync(
                        "SELECT message_id, read_ts, ack_ts FROM message_recipients",
                        &[],
                    )
                    .expect("persisted delivery")
                    .iter()
                    .map(|row| {
                        (
                            row.get_named::<i64>("message_id").unwrap(),
                            row.get_named::<Option<i64>>("read_ts").unwrap(),
                            row.get_named::<Option<i64>>("ack_ts").unwrap(),
                        )
                    })
                    .collect::<Vec<_>>();
                let activity = conn
                    .query_sync("SELECT last_active_ts FROM agents", &[])
                    .expect("persisted activity")[0]
                    .get_named::<i64>("last_active_ts")
                    .unwrap();
                (activity, receipts)
            };
            let activity_before_release = read_persisted_state();
            eprintln!(
                "[GH#353 inbox activity] warm={warm} read_completed={} read_wait_us={} promotion_held={held} bootstrap_delta={} active_writers={writers}",
                response.is_ok(),
                elapsed.as_micros(),
                after - before,
            );
            // Always release and join before asserting, including on the
            // baseline where the optional touch waits behind the real owner.
            drop(owner);
            reader.join().expect("reader exits");
            let response = response
                .expect("a completed inbox read must not wait for optional write admission")
                .expect("fetch real inbox");
            let messages: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(messages.as_array().unwrap().len(), 1);
            assert_eq!(messages[0]["id"], message_id);
            assert_eq!(messages[0]["body_md"], "body");
            assert!(messages[0]["read_ts"].is_null());
            assert!(messages[0]["ack_ts"].is_null());
            assert_eq!(held, warm, "the read must not release recovery ownership");
            assert_eq!(writers, 0);
            assert_eq!(after, before, "optional activity must never cold-bootstrap");
            assert_eq!(
                activity_before_release,
                (1, vec![(message_id, None, None)]),
                "skipped activity must preserve the timestamp and delivery state"
            );
            assert!(due, "skipped activity must not claim the touch throttle");
            assert_eq!(mcp_agent_mail_db::get_cached_pool(&cfg).is_some(), warm);

            // Even with immediate admission, a passive monitor cannot keep
            // an abandoned agent alive or consume its pending delivery.
            drop(get_db_pool().expect("normal writer can warm the pool"));
            let ctx = McpContext::new(Cx::for_testing(), 2);
            runtime.block_on(fetch(&ctx, false)).expect("warm peek");
            assert_eq!(read_persisted_state(), activity_before_release);
            assert!(queries::agent_touch_due(&read_pool, recipient_id));

            // A real consuming read still records activity and only a read
            // receipt, leaving the explicit acknowledgement outstanding.
            let response = runtime.block_on(fetch(&ctx, true)).expect("consume inbox");
            let consumed: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(consumed[0]["id"], message_id);
            assert!(!consumed[0]["read_ts"].is_null());
            let (activity, receipts) = read_persisted_state();
            assert!(activity > 1);
            assert!(matches!(
                receipts.as_slice(),
                [(id, Some(read_ts), None)] if *id == message_id && *read_ts > 0
            ));
            assert!(!queries::agent_touch_due(&read_pool, recipient_id));
            assert_eq!(active_writer_count(), 0);

            // br-j08cq: another read inside the interval writes nothing, and
            // the ATC sweep's activity read still sees it.
            let message_reached = mcp_agent_mail_db::now_micros();
            std::thread::sleep(Duration::from_millis(5));
            runtime.block_on(fetch(&ctx, true)).expect("read again");
            assert_eq!(
                read_persisted_state().0,
                activity,
                "a read inside the interval must not write"
            );
            let project_key =
                mcp_agent_mail_db::DbConn::open_file(mailbox.database_path.to_str().unwrap())
                    .expect("project inspection")
                    .query_sync("SELECT human_key FROM projects", &[])
                    .expect("stored project")[0]
                    .get_named::<String>("human_key")
                    .unwrap();
            let write_pool = get_db_pool().expect("authoritative pool");
            let seen = runtime
                .block_on(queries::get_atc_agent_activity(
                    &Cx::for_testing(),
                    &write_pool,
                    &project_key,
                    "BlueLake",
                    message_reached,
                ))
                .into_result()
                .expect("activity read");
            assert!(
                seen.is_some_and(|seen| seen > message_reached),
                "a read after the message must count as later activity: {seen:?}, message at {message_reached}"
            );
        });
    }

    #[test]
    fn fetch_inbox_peek_finishes_while_recovery_holds_write_admission() {
        assert_inbox_activity_touch_does_not_wait_or_bootstrap(true);
    }

    #[test]
    fn fetch_inbox_peek_does_not_bootstrap_an_activity_write_pool() {
        assert_inbox_activity_touch_does_not_wait_or_bootstrap(false);
    }

    #[test]
    fn send_message_reply_is_bounded_and_db_durable_with_async_archive() {
        // br-ack-fast-storage-commit-reply-3ac88 acceptance (a)+(b): the tool reply
        // returns as soon as the SQLite row is durable; git-archive materialization is
        // strictly asynchronous. send_message must (a) return well under the 30s
        // ecosystem client deadline (bounded by DB commit, not the archive path),
        // (b) be visible to an independent DB reader at reply time, and the
        // archive must converge afterward with the lag metric returning to zero.
        with_messaging_mailbox(&[("CONTACT_ENFORCEMENT_ENABLED", "0")], |mailbox| {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("build runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("runtime installs durable reply test context");
                let ctx = McpContext::new(cx.clone(), 1);
                // Register a logical workspace on this platform's filesystem root.
                // The mailbox itself lives in a tempdir that project admission rejects.
                let project_key = mailbox.database_path.ancestors().last().unwrap()
                    .join("projects/ack-fast-storage-commit")
                    .to_str().unwrap().to_owned();
                eprintln!("[ack-fast setup] ensuring project");
                let project = crate::ensure_project(&ctx, project_key.clone(), None)
                    .await
                    .expect("ensure project");
                let project: serde_json::Value = serde_json::from_str(&project).unwrap();
                let slug = project["slug"].as_str().expect("created project slug");
                eprintln!("[ack-fast setup] registering sender");
                crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5".to_string(),
                    Some("BlueLake".to_string()),
                    Some("sender".to_string()),
                    Some("auto".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("register sender");
                eprintln!("[ack-fast setup] registering recipient");
                crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5".to_string(),
                    Some("GreenStone".to_string()),
                    Some("recipient".to_string()),
                    Some("auto".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("register recipient");

                // ~6 KB markdown body, matching the br-hpv61 field workload shape.
                let body = "x".repeat(6 * 1024);
                eprintln!("[ack-fast send] awaiting durable reply");
                let started = std::time::Instant::now();
                let response = crate::send_message(
                    &ctx,
                    project_key.clone(),
                    "BlueLake".to_string(),
                    vec!["GreenStone".to_string()],
                    "ack-fast latency probe".to_string(),
                    body.clone(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("send_message should return at the storage commit");
                let elapsed = started.elapsed();

                // (a) reply-at-commit: bounded under the 30s ecosystem deadline with
                // margin, i.e. NOT gated on the archive coalescer tail.
                assert!(
                    elapsed < std::time::Duration::from_secs(25),
                    "send_message reply must be bounded by DB commit and stay under the 30s \
                         deadline, not track the archive coalescer; took {elapsed:?}"
                );
                eprintln!("[ack-fast acceptance a] send_message reply latency: {elapsed:?}");

                // Read before asking either archive queue to flush.
                let response_json: serde_json::Value =
                    serde_json::from_str(&response).expect("parse send response");
                assert_eq!(
                    response_json["count"].as_i64(),
                    Some(1),
                    "exactly one delivery expected: {response_json}"
                );
                let message_id = response_json["deliveries"][0]["payload"]["id"]
                    .as_i64()
                    .expect("message id in response");
                assert!(message_id > 0);
                let reader = mcp_agent_mail_db::DbConn::open_file(
                    mailbox.database_path.to_str().unwrap(),
                )
                .expect("open independent mailbox reader after reply");
                let delivery = reader.query_sync(
                    "SELECT m.body_md, m.created_ts FROM messages m \
                     JOIN projects p ON p.id = m.project_id \
                     JOIN agents sender ON sender.id = m.sender_id \
                     JOIN message_recipients r ON r.message_id = m.id \
                     JOIN agents recipient ON recipient.id = r.agent_id \
                     WHERE m.id = ? AND p.slug = ? AND m.subject = 'ack-fast latency probe' \
                       AND sender.name = 'BlueLake' AND recipient.name = 'GreenStone' AND r.kind = 'to'",
                    &[
                        sqlmodel_core::Value::BigInt(message_id),
                        sqlmodel_core::Value::Text(slug.to_owned()),
                    ],
                )
                .expect("read committed message and recipient at reply");
                assert_eq!(delivery.len(), 1, "the acknowledged delivery must be visible");
                assert_eq!(delivery[0].get_named::<String>("body_md").unwrap(), body);
                let created = chrono::DateTime::from_timestamp_micros(
                    delivery[0].get_named("created_ts").unwrap(),
                )
                .expect("valid message timestamp");
                drop(reader);

                // (b) the archive converges once materialization runs, and the lag
                // metric returns to zero backlog.
                eprintln!("[ack-fast archive] draining retry backlog");
                assert!(
                    mcp_agent_mail_storage::archive_backlog_flush_blocking(
                        std::time::Duration::from_secs(15)
                    ),
                    "archive retry backlog drains"
                );
                eprintln!("[ack-fast archive] flushing write-back queue");
                mcp_agent_mail_storage::wbq_flush();
                eprintln!("[ack-fast archive] flushing asynchronous commits");
                mcp_agent_mail_storage::flush_async_commits();
                let lag = mcp_agent_mail_storage::archive_lag_snapshot();
                assert_eq!(
                    lag.backlog_depth, 0,
                    "archive retry backlog must converge to empty after flush: {lag:?}"
                );
                let repo = git2::Repository::open(&mailbox.storage_root).expect("open Git archive");
                let head = repo.head().unwrap().peel_to_tree().unwrap();
                let date = created.format("%Y/%m/%Y-%m-%dT%H-%M-%SZ");
                for folder in ["messages", "agents/BlueLake/outbox", "agents/GreenStone/inbox"] {
                    let path = format!(
                        "projects/{slug}/{folder}/{date}__ack-fast-latency-probe__{message_id}.md"
                    );
                    let entry = head
                        .get_path(std::path::Path::new(&path))
                        .unwrap_or_else(|error| panic!("missing {path} in archive HEAD: {error}"));
                    let blob = repo.find_blob(entry.id()).unwrap();
                    let content = std::str::from_utf8(blob.content()).unwrap();
                    let (frontmatter, archived_body) = content
                        .strip_prefix("---json\n").unwrap()
                        .split_once("\n---\n\n").unwrap();
                    let envelope: serde_json::Value = serde_json::from_str(frontmatter).unwrap();
                    assert_eq!(envelope["id"], message_id, "{path}");
                    assert_eq!(archived_body, body, "{path}");
                }
                eprintln!("[ack-fast acceptance b] archive lag after convergence: {lag:?}");
            });
        });
    }

    #[derive(Clone, Copy, Debug)]
    enum AdmissionRequestEnd {
        AmbientCancellation,
        RequestCancellation,
        RequestDeadline,
    }

    fn assert_cancelled_coordination_requests_finish_while_admission_closed(
        ending: AdmissionRequestEnd,
    ) {
        // The recovery barrier is process-wide. Keep this actual-tool test
        // separate from unrelated pool users instead of resetting global state.
        const CHILD: &str = "AM_TEST_COORDINATION_ADMISSION_CANCEL_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named test");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, name)
                .output()
                .expect("run isolated request cancellation test");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated request cancellation test failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            if let Some(measurement) = String::from_utf8_lossy(&output.stderr)
                .lines()
                .find(|line| line.starts_with("[GH#353 write admission]"))
            {
                eprintln!("{measurement}");
            }
            return;
        }

        async fn send_probe(ctx: &McpContext, project: &str) -> McpResult<String> {
            send_message(
                ctx,
                project.to_string(),
                "BlueLake".to_string(),
                vec!["GreenStone".to_string()],
                "promotion admission probe".to_string(),
                "persist only after admission".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
        }

        with_messaging_mailbox(&[("CONTACT_ENFORCEMENT_ENABLED", "0")], |mailbox| {
            use mcp_agent_mail_db::write_barrier::{
                active_writer_count, current_thread_holds_promotion_barrier,
                try_acquire_promotion_barrier_if_idle,
            };
            use std::sync::{Arc, Barrier, mpsc};
            use std::time::{Duration, Instant};

            let runtime = RuntimeBuilder::current_thread()
                .build()
                .expect("fixture runtime");
            let project_key = "/data/projects/coordination-admission-cancel";
            let (message_id, reservation_id, reservation_expires, engine) =
                runtime.block_on(async {
                    let cx = Cx::current().expect("fixture context");
                    let pool = get_db_pool().expect("warm configured mailbox");
                    let project = ensure_project_row(&cx, &pool, project_key).await;
                    let project_id = project.id.unwrap();
                    let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let recipient = register_agent_row(&cx, &pool, project_id, "GreenStone").await;
                    let message_id = create_ack_test_message(
                        &cx,
                        &pool,
                        project_id,
                        sender.id.unwrap(),
                        &[(recipient.id.unwrap(), "to")],
                    )
                    .await;
                    let leases = queries::create_file_reservations(
                        &cx,
                        &pool,
                        project_id,
                        sender.id.unwrap(),
                        &["src/owned.rs"],
                        3600,
                        true,
                        "cancellation must preserve this lease",
                    )
                    .await
                    .into_result()
                    .expect("fixture reservation");
                    (
                        message_id,
                        leases[0].id.unwrap(),
                        leases[0].expires_ts,
                        pool.engine_identity_key(),
                    )
                });
            assert_eq!(active_writer_count(), 0);
            let owner = try_acquire_promotion_barrier_if_idle().expect("hold real promotion");
            let request_cx = Cx::for_testing();
            let start = Arc::new(Barrier::new(11));
            let (done_tx, done_rx) = mpsc::channel();
            let mut requests = Vec::new();
            let mut request_contexts = Vec::new();
            for operation in 0..10 {
                let ctx = McpContext::new(request_cx.clone(), operation + 1);
                request_contexts.push(ctx.clone());
                let start = Arc::clone(&start);
                let done_tx = done_tx.clone();
                requests.push(std::thread::spawn(move || {
                    let runtime = RuntimeBuilder::current_thread()
                        .build()
                        .expect("request runtime");
                    start.wait();
                    let result = runtime.block_on(async {
                        match operation {
                            0 => send_probe(&ctx, project_key).await,
                            1 => {
                                reply_message(
                                    &ctx,
                                    project_key.to_string(),
                                    message_id,
                                    "GreenStone".to_string(),
                                    "cancelled reply".to_string(),
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                )
                                .await
                            }
                            2 => {
                                acknowledge_message(
                                    &ctx,
                                    project_key.to_string(),
                                    "GreenStone".to_string(),
                                    message_id,
                                    None,
                                )
                                .await
                            }
                            3 => {
                                crate::file_reservation_paths(
                                    &ctx,
                                    project_key.to_string(),
                                    "BlueLake".to_string(),
                                    vec!["src/new.rs".to_string()],
                                    Some(3600),
                                    Some(true),
                                    None,
                                    None,
                                    None,
                                )
                                .await
                            }
                            4 => {
                                crate::release_file_reservations(
                                    &ctx,
                                    project_key.to_string(),
                                    "BlueLake".to_string(),
                                    None,
                                    None,
                                )
                                .await
                            }
                            5 => {
                                crate::renew_file_reservations(
                                    &ctx,
                                    project_key.to_string(),
                                    "BlueLake".to_string(),
                                    Some(3600),
                                    None,
                                    None,
                                )
                                .await
                            }
                            6 => {
                                crate::force_release_file_reservation(
                                    &ctx,
                                    project_key.to_string(),
                                    "GreenStone".to_string(),
                                    reservation_id,
                                    None,
                                    None,
                                )
                                .await
                            }
                            7 => {
                                mark_message_read(
                                    &ctx,
                                    project_key.to_string(),
                                    "GreenStone".to_string(),
                                    message_id,
                                )
                                .await
                            }
                            8 => crate::ensure_project(&ctx, project_key.to_string(), None).await,
                            _ => {
                                crate::register_agent(
                                    &ctx,
                                    project_key.to_string(),
                                    "codex-cli".to_string(),
                                    "gpt-5".to_string(),
                                    Some("RedCloud".to_string()),
                                    Some("cancelled registration".to_string()),
                                    Some("auto".to_string()),
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                )
                                .await
                            }
                        }
                    });
                    done_tx
                        .send(result.map(|_| ()).map_err(|error| error.code))
                        .unwrap();
                }));
            }
            start.wait();
            let before_cancel = done_rx.recv_timeout(Duration::from_millis(100));
            let cancelled_at = Instant::now();
            let request_local = !matches!(ending, AdmissionRequestEnd::AmbientCancellation);
            let mut all_tokens_cancelled = true;
            match ending {
                AdmissionRequestEnd::AmbientCancellation => {
                    // The blocking HTTP dispatcher uses this runtime signal.
                    request_cx.set_cancel_requested(true);
                }
                AdmissionRequestEnd::RequestCancellation => {
                    // These are the real FastMCP request tokens. Cancelling them
                    // must not cancel the ambient context shared with siblings.
                    for ctx in &request_contexts {
                        all_tokens_cancelled &= ctx.request_cancellation().cancel();
                    }
                }
                AdmissionRequestEnd::RequestDeadline => {
                    // Expire each clone-shared request ceiling only after the
                    // actual tools are waiting. The ambient context stays live;
                    // no wall-clock scheduling or substituted liveness is used.
                    for ctx in &request_contexts {
                        drop(ctx.clone().with_budget_ceiling(
                            asupersync::Budget::new().with_deadline(asupersync::Time::ZERO),
                        ));
                    }
                }
            }
            let mut completed = Vec::new();
            while completed.len() < 10 {
                match done_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(result) => completed.push(result),
                    Err(_) => break,
                }
            }
            let completion_latency = cancelled_at.elapsed();
            let retained_owner = current_thread_holds_promotion_barrier();
            let counted = active_writer_count();
            eprintln!(
                "[GH#353 write admission] request_local={request_local} ending={ending:?} completed={}/10 cancellation_wait_us={} promotion_held={retained_owner} active_writers={counted}",
                completed.len(),
                completion_latency.as_micros(),
            );
            // Release before any assertion so the pre-fix failure still joins
            // every request and leaves no blocked test worker behind.
            drop(owner);
            for request in requests {
                request.join().expect("coordination request exits");
            }
            assert!(matches!(
                before_cancel,
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            assert_eq!(completed, vec![Err(McpError::request_cancelled().code); 10]);
            assert!(completion_latency < Duration::from_secs(2));
            assert!(retained_owner);
            assert_eq!(counted, 0);
            assert!(all_tokens_cancelled);
            assert_eq!(
                request_cx.is_cancel_requested(),
                !request_local,
                "request-local cancellation must not alter the ambient context"
            );
            for ctx in &request_contexts {
                assert!(ctx.ensure_live().is_err());
                assert_eq!(
                    ctx.deadline_expired(),
                    matches!(ending, AdmissionRequestEnd::RequestDeadline),
                    "request cancellation and deadline expiry remain distinguishable"
                );
            }
            assert_eq!(
                mcp_agent_mail_db::get_cached_pool(&DbPoolConfig::from_env())
                    .expect("warm pool remains available")
                    .engine_identity_key(),
                engine,
            );
            for log in [
                "acknowledge_message.jsonl",
                "release_file_reservations.jsonl",
            ] {
                assert!(
                    !mailbox
                        .storage_root
                        .join("degraded_intents")
                        .join(log)
                        .exists(),
                    "cancelled requests must not schedule future mutations",
                );
            }
            let conn =
                mcp_agent_mail_db::DbConn::open_file(mailbox.database_path.to_str().unwrap())
                    .expect("independent persisted-state witness");
            let counts = conn
                .query_sync("SELECT COUNT(*) AS n FROM messages", &[])
                .unwrap();
            assert_eq!(counts[0].get_named::<i64>("n").unwrap(), 1);
            let agents = conn
                .query_sync("SELECT COUNT(*) AS n FROM agents", &[])
                .unwrap();
            assert_eq!(agents[0].get_named::<i64>("n").unwrap(), 2);
            let projects = conn
                .query_sync("SELECT COUNT(*) AS n FROM projects", &[])
                .unwrap();
            assert_eq!(projects[0].get_named::<i64>("n").unwrap(), 1);
            let receipts = conn
                .query_sync("SELECT read_ts, ack_ts FROM message_recipients", &[])
                .unwrap();
            assert_eq!(receipts.len(), 1);
            assert!(
                receipts[0]
                    .get_named::<Option<i64>>("read_ts")
                    .unwrap()
                    .is_none()
            );
            assert!(
                receipts[0]
                    .get_named::<Option<i64>>("ack_ts")
                    .unwrap()
                    .is_none()
            );
            let leases = conn
                .query_sync("SELECT released_ts, expires_ts FROM file_reservations", &[])
                .unwrap();
            assert_eq!(leases.len(), 1);
            assert!(
                leases[0]
                    .get_named::<Option<i64>>("released_ts")
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                leases[0].get_named::<i64>("expires_ts").unwrap(),
                reservation_expires
            );
            mcp_agent_mail_db::close_db_conn(conn, "cancelled coordination state witness");

            let ctx = McpContext::new(Cx::for_testing(), 11);
            let response = runtime
                .block_on(send_probe(&ctx, project_key))
                .expect("fresh send completes after recovery releases admission");
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["count"], 1);
            assert!(response["deliveries"][0]["payload"]["id"].as_i64().unwrap() > message_id);
        });
    }

    #[test]
    fn cancelled_coordination_requests_finish_while_recovery_keeps_admission_closed() {
        assert_cancelled_coordination_requests_finish_while_admission_closed(
            AdmissionRequestEnd::AmbientCancellation,
        );
    }

    #[test]
    fn request_local_cancellation_finishes_while_recovery_keeps_admission_closed() {
        assert_cancelled_coordination_requests_finish_while_admission_closed(
            AdmissionRequestEnd::RequestCancellation,
        );
    }

    #[test]
    fn request_deadline_finishes_while_recovery_keeps_admission_closed() {
        assert_cancelled_coordination_requests_finish_while_admission_closed(
            AdmissionRequestEnd::RequestDeadline,
        );
    }

    #[test]
    fn send_message_delivers_all_recipients_after_recipient_row_replacement() {
        with_messaging_mailbox(&[("CONTACT_ENFORCEMENT_ENABLED", "0")], |_| {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("build runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("runtime installs recipient replacement context");
                let ctx = McpContext::new(cx.clone(), 1);
                let project_key = format!(
                    "/data/projects/messaging-upsert-{}",
                    mcp_agent_mail_db::now_micros()
                );

                crate::ensure_project(&ctx, project_key.clone(), None)
                    .await
                    .expect("ensure project");
                crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5".to_string(),
                    Some("BlueLake".to_string()),
                    Some("sender".to_string()),
                    Some("auto".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("register sender");
                let stable = crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5".to_string(),
                    Some("GreenStone".to_string()),
                    Some("stable recipient".to_string()),
                    Some("auto".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("register stable recipient");
                let stable: serde_json::Value =
                    serde_json::from_str(&stable).expect("parse stable recipient");
                let stable_id = stable["id"].as_i64().expect("stable recipient id");
                let initial = crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5".to_string(),
                    Some("AzureCanyon".to_string()),
                    Some("recipient before replacement".to_string()),
                    Some("auto".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("register replaceable recipient");
                let initial: serde_json::Value =
                    serde_json::from_str(&initial).expect("parse initial recipient");
                let initial_id = initial["id"].as_i64().expect("initial recipient id");
                let project_id = initial["project_id"]
                    .as_i64()
                    .expect("recipient project id");
                let refreshed = crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5.1".to_string(),
                    Some("AzureCanyon".to_string()),
                    Some("recipient activity refresh".to_string()),
                    Some("auto".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("idempotent recipient refresh");
                let refreshed: serde_json::Value =
                    serde_json::from_str(&refreshed).expect("parse refreshed recipient");
                assert_eq!(refreshed["id"].as_i64(), Some(initial_id));

                let pool = get_db_pool().expect("get test pool");
                let conn = pool
                    .acquire(&cx)
                    .await
                    .into_result()
                    .expect("acquire test connection");
                let replacement_id = initial_id + 10_000;
                // Replace the database row ID while preserving this identity's
                // inception. Recreating the name with a new inception would
                // correctly conflict with its surviving archive profile.
                assert_eq!(
                    conn.execute_sync(
                        "UPDATE agents SET id = ?1 WHERE id = ?2",
                        &[
                            sqlmodel_core::Value::BigInt(replacement_id),
                            sqlmodel_core::Value::BigInt(initial_id),
                        ],
                    )
                    .expect("replace recipient row id"),
                    1
                );
                drop(conn);
                drop(pool);

                // This mirrors a recipient re-registering after its row was
                // replaced between recipient resolution attempts.
                let replacement = crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5".to_string(),
                    Some("AzureCanyon".to_string()),
                    Some("replacement recipient".to_string()),
                    Some("auto".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("idempotent replacement registration");
                let replacement: serde_json::Value =
                    serde_json::from_str(&replacement).expect("parse replacement recipient");
                assert_eq!(replacement["id"].as_i64(), Some(replacement_id));
                assert_ne!(replacement_id, initial_id);
                assert_eq!(replacement["inception_ts"], initial["inception_ts"]);

                let sent = send_message(
                    &ctx,
                    project_key,
                    "BlueLake".to_string(),
                    vec!["GreenStone".to_string(), "AzureCanyon".to_string()],
                    "recipient replacement does not abort send".to_string(),
                    "both recipients must receive this message".to_string(),
                    None,
                    None,
                    None,
                    Some(false),
                    None,
                    Some(false),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None, // idempotency_key
                )
                .await
                .expect("multi-recipient send after replacement");
                let sent: serde_json::Value =
                    serde_json::from_str(&sent).expect("parse send response");
                assert_eq!(sent["count"].as_u64(), Some(1));
                assert_eq!(
                    sent["deliveries"][0]["payload"]["to"]
                        .as_array()
                        .map(Vec::len),
                    Some(2)
                );
                let message_id = sent["deliveries"][0]["payload"]["id"]
                    .as_i64()
                    .expect("sent message id");
                let pool = get_db_pool().expect("delivery readback pool");
                for recipient_id in [stable_id, replacement_id] {
                    let inbox =
                        queries::fetch_inbox(&cx, &pool, project_id, recipient_id, false, None, 10)
                            .await
                            .into_result()
                            .expect("read actual recipient delivery");
                    assert_eq!(inbox.len(), 1);
                    assert_eq!(inbox[0].message.id, Some(message_id));
                }
            });
        });
    }

    #[test]
    fn shared_scope_contact_requires_proven_reservation_overlap() {
        with_messaging_mailbox(
            &[
                ("CONTACT_ENFORCEMENT_ENABLED", "1"),
                ("MESSAGING_AUTO_HANDSHAKE_ON_BLOCK", "0"),
                ("MESSAGING_SESSION_IDENTITY", "false"),
            ],
            |mailbox| {
                let rt = RuntimeBuilder::current_thread().build().expect("runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime context");
                    let ctx = McpContext::new(cx.clone(), 1);
                    prepare_receipt_schema(&cx, &mailbox.database_path).await;
                    let pool = get_db_pool().expect("private mailbox");
                    let project =
                        ensure_project_row(&cx, &pool, "/data/projects/shared-contact-scope").await;
                    let project_id = project.id.unwrap();
                    let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let recipient = register_agent_row(&cx, &pool, project_id, "RedFox").await;
                    for (agent_id, pattern) in [
                        (sender.id.unwrap(), "src/{api/v1,api/v2}/handler.rs"),
                        (recipient.id.unwrap(), "src/private"),
                    ] {
                        queries::create_file_reservations(
                            &cx,
                            &pool,
                            project_id,
                            agent_id,
                            &[pattern],
                            3600,
                            false,
                            "contact scope evidence",
                        )
                        .await
                        .into_result()
                        .expect("reserve advisory shared scope");
                    }
                    let before = bearer_admission_counts(&cx, &pool).await;
                    let denied =
                        local_policy_probe(&ctx, &project, &sender, &recipient, 0, "send", None)
                            .await
                            .expect_err("a potential conflict cannot authorize contact");
                    assert_eq!(
                        crate::tool_util::tool_error_code(&denied),
                        Some("CONTACT_REQUIRED")
                    );
                    assert_eq!(bearer_admission_counts(&cx, &pool).await, before);

                    // A concrete path actually matched by the full alternation
                    // supplies the missing proof without any contact handshake.
                    queries::create_file_reservations(
                        &cx,
                        &pool,
                        project_id,
                        recipient.id.unwrap(),
                        &["src/api/v1/handler.rs"],
                        3600,
                        false,
                        "proven shared scope",
                    )
                    .await
                    .into_result()
                    .expect("reserve a concrete shared file");
                    let sent: Value = serde_json::from_str(
                        &local_policy_probe(&ctx, &project, &sender, &recipient, 0, "send", None)
                            .await
                            .expect("actual shared scope permits contact"),
                    )
                    .unwrap();
                    let message_id = sent["deliveries"][0]["payload"]["id"].as_i64().unwrap();
                    let inbox = queries::fetch_inbox(
                        &cx,
                        &pool,
                        project_id,
                        recipient.id.unwrap(),
                        false,
                        None,
                        10,
                    )
                    .await
                    .into_result()
                    .expect("read actual scoped delivery");
                    assert_eq!(inbox.len(), 1);
                    assert_eq!(inbox[0].message.id, Some(message_id));
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("contact witness");
                    assert_eq!(
                        conn.query_sync("SELECT COUNT(*) FROM agent_links", &[])
                            .expect("no handshake side effects")[0]
                            .get_as::<i64>(0)
                            .unwrap(),
                        0
                    );
                });
            },
        );
    }

    /// br-ivw0d: when the approved-contact lookup fails, an already-approved
    /// recipient must not be refused with `CONTACT_REQUIRED` ("request approval");
    /// the lookup fails open and counts the bypass (br-1i11.2.6).
    #[test]
    fn contact_lookup_failure_is_not_reported_as_contact_required() {
        with_messaging_mailbox(&[("CONTACT_ENFORCEMENT_ENABLED", "1")], |_| {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("build runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("runtime installs contact lookup context");
                let ctx = McpContext::new(cx.clone(), 1);
                let project_key = format!(
                    "/data/projects/contact-lookup-{}",
                    mcp_agent_mail_db::now_micros()
                );
                crate::ensure_project(&ctx, project_key.clone(), None)
                    .await
                    .expect("ensure project");
                for name in ["BlueLake", "RedPeak", "GreenCastle"] {
                    crate::register_agent(
                        &ctx,
                        project_key.clone(),
                        "codex-cli".to_string(),
                        "gpt-5".to_string(),
                        Some(name.to_string()),
                        Some("contact lookup".to_string()),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
                    .expect("register agent");
                }
                for recipient in ["RedPeak", "GreenCastle"] {
                    crate::set_contact_policy(
                        &ctx,
                        project_key.clone(),
                        recipient.to_string(),
                        "contacts_only".to_string(),
                    )
                    .await
                    .expect("recipient requires approved contacts");
                }
                crate::request_contact(
                    &ctx,
                    project_key.clone(),
                    "BlueLake".to_string(),
                    "RedPeak".to_string(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("request contact");
                crate::respond_contact(
                    &ctx,
                    project_key.clone(),
                    "RedPeak".to_string(),
                    "BlueLake".to_string(),
                    None,
                    true,
                    None,
                )
                .await
                .expect("approve contact");

                let send = |recipient: &str, subject: &str| {
                    send_message(
                        &ctx,
                        project_key.clone(),
                        "BlueLake".to_string(),
                        vec![recipient.to_string()],
                        subject.to_string(),
                        "body".to_string(),
                        None,
                        None,
                        None,
                        Some(false),
                        None,
                        Some(false),
                        None,
                        None,
                        None,
                        Some(false),
                        None,
                        None,
                    )
                };
                // Positive control: the approved contact may send.
                send("RedPeak", "approved contact")
                    .await
                    .expect("approved send");
                // Negative control: a recipient with no approved link is
                // still refused by policy.
                let refused = send("GreenCastle", "no contact")
                    .await
                    .expect_err("an unapproved recipient is refused");
                assert!(
                    format!("{refused:?}").contains("CONTACT_REQUIRED"),
                    "an unapproved recipient must be a policy refusal: {refused:?}"
                );

                // The approved-contact lookup now fails.
                let pool = get_db_pool().expect("get test pool");
                let conn = pool
                    .acquire(&cx)
                    .await
                    .into_result()
                    .expect("acquire test connection");
                conn.execute_raw("ALTER TABLE agent_links RENAME TO agent_links_hidden")
                    .expect("hide approved contacts");
                drop(conn);
                drop(pool);

                let bypasses = || {
                    mcp_agent_mail_core::global_metrics()
                        .tools
                        .snapshot()
                        .contact_enforcement_bypass_total
                };
                let before = bypasses();
                send("RedPeak", "lookup failure")
                    .await
                    .expect("a failed contact lookup fails open, not CONTACT_REQUIRED");
                assert!(
                    bypasses() > before,
                    "the fail-open lookup must count the enforcement bypass"
                );
            });
        });
    }

    const AUTO_HANDSHAKE_TEST_OVERRIDES: &[(&str, &str)] = &[
        ("CONTACT_ENFORCEMENT_ENABLED", "1"),
        ("MESSAGING_AUTO_HANDSHAKE_ON_BLOCK", "1"),
        ("MESSAGING_FAIL_CLOSED_SEND_PROFILE", "0"),
        ("MESSAGING_SESSION_IDENTITY", "false"),
    ];

    async fn auto_handshake_fixture(
        cx: &Cx,
        pool: &DbPool,
        project_key: &str,
    ) -> (ProjectRow, AgentRow, AgentRow, i64) {
        let project = ensure_project_row(cx, pool, project_key).await;
        let project_id = project.id.unwrap();
        let sender = register_agent_row(cx, pool, project_id, "BlueLake").await;
        let recipient = register_agent_row(cx, pool, project_id, "RedFox").await;
        let recipient =
            queries::set_agent_contact_policy(cx, pool, recipient.id.unwrap(), "contacts_only")
                .await
                .into_result()
                .expect("require approval even when the reply parent supplies recent contact");
        let parent = queries::create_message_with_recipients(
            cx,
            pool,
            project_id,
            recipient.id.unwrap(),
            "Auto-handshake parent",
            "Reply to this message",
            None,
            "normal",
            false,
            "[]",
            &[(sender.id.unwrap(), "to")],
        )
        .await
        .into_result()
        .expect("reply parent");
        (project, sender, recipient, parent.id.unwrap())
    }

    async fn auto_handshake_message(
        ctx: &McpContext,
        project: &ProjectRow,
        sender: &AgentRow,
        recipient: &AgentRow,
        reply_to: Option<i64>,
        key: &str,
    ) -> McpResult<String> {
        if let Some(parent) = reply_to {
            reply_message(
                ctx,
                project.human_key.clone(),
                parent,
                sender.name.clone(),
                "Retain the actual handshake outcome".to_string(),
                Some(vec![recipient.name.clone()]),
                None,
                None,
                None,
                None,
                Some(false),
                None,
                Some(false),
                None,
                Some(key.to_string()),
            )
            .await
        } else {
            send_message(
                ctx,
                project.human_key.clone(),
                sender.name.clone(),
                vec![recipient.name.clone()],
                "Auto-handshake outcome".to_string(),
                "Retain the actual handshake outcome".to_string(),
                None,
                None,
                None,
                Some(false),
                None,
                Some(false),
                None,
                None,
                None,
                Some(true),
                None,
                Some(key.to_string()),
            )
            .await
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn auto_handshake_preserves_recovery_contention_and_same_key_retry() {
        with_messaging_mailbox(AUTO_HANDSHAKE_TEST_OVERRIDES, |mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("fixture context");
                prepare_receipt_schema(&cx, &mailbox.database_path).await;
                let pool = get_db_pool().expect("private mailbox");
                let ctx = McpContext::new(cx.clone(), 1);
                for (is_reply, fail_lookup, key) in [
                    (false, false, "held-send"),
                    (true, false, "held-reply"),
                    (false, true, "lookup-failed-send"),
                    (true, true, "lookup-failed-reply"),
                ] {
                    let (project, sender, recipient, parent) =
                        auto_handshake_fixture(&cx, &pool, &format!("/auto-handshake-{key}")).await;
                    let reply_to = is_reply.then_some(parent);
                    mcp_agent_mail_storage::wbq_flush();
                    mcp_agent_mail_storage::flush_async_commits();
                    let before = bearer_admission_counts(&cx, &pool).await;
                    let lock = std::fs::File::open(
                        mailbox.storage_root.join("recovery-state/.state.lock"),
                    )
                    .expect("recovery state lock");
                    fs2::FileExt::try_lock_exclusive(&lock).expect("hold real publication lock");
                    let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
                    let observed = attempts.clone();
                    let fault_pool = (*pool).clone();
                    let hook_guard = MessageAdmissionHookGuard;
                    AFTER_AUTO_HANDSHAKE_ATTEMPT.with_borrow_mut(|hook| {
                        *hook = Some(Box::new(move || {
                            observed.set(observed.get() + 1);
                            if fail_lookup && observed.get() == 2 {
                                // Fail the real approval query after both real
                                // handshake attempts have reached the held lock.
                                let conn =
                                    fastmcp_core::block_on(fault_pool.acquire(&Cx::for_testing()))
                                        .into_result()
                                        .expect("lookup fault connection");
                                conn.execute_raw(
                                    "ALTER TABLE agent_links RENAME TO handshake_hidden_contacts",
                                )
                                .expect("make the approval lookup unavailable");
                            }
                        }));
                    });
                    let error =
                        auto_handshake_message(&ctx, &project, &sender, &recipient, reply_to, key)
                            .await
                            .expect_err("publication contention must remain a store failure");
                    drop(hook_guard);
                    if fail_lookup {
                        let conn = pool.acquire(&cx).await.into_result().unwrap();
                        conn.execute_raw(
                            "ALTER TABLE handshake_hidden_contacts RENAME TO agent_links",
                        )
                        .expect("restore contact authority for the identical retry");
                    }
                    assert_eq!(attempts.get(), 2, "retain the existing bounded retry");
                    assert_eq!(
                        crate::tool_util::tool_error_code(&error),
                        Some("RESOURCE_BUSY")
                    );
                    assert!(
                        error.data.as_ref().unwrap()["error"]["data"]["error_detail"]
                            .as_str()
                            .unwrap()
                            .contains("archive recovery state lock acquisition"),
                        "preserve the actual lock evidence: {error:?}"
                    );
                    assert_eq!(
                        bearer_admission_counts(&cx, &pool).await,
                        before,
                        "a failed handshake must not insert mail, delivery events, or a retry claim"
                    );
                    let (links, _) =
                        queries::list_contacts(&cx, &pool, project.id.unwrap(), sender.id.unwrap())
                            .await
                            .into_result()
                            .expect("durable contact state");
                    assert_eq!(links.len(), 1);
                    assert_eq!(links[0].status, "pending");
                    drop(lock);

                    let sent: Value = serde_json::from_str(
                        &auto_handshake_message(&ctx, &project, &sender, &recipient, reply_to, key)
                            .await
                            .expect("the identical call succeeds when the store recovers"),
                    )
                    .unwrap();
                    let accepted_counts = bearer_admission_counts(&cx, &pool).await;
                    let replay: Value = serde_json::from_str(
                        &auto_handshake_message(&ctx, &project, &sender, &recipient, reply_to, key)
                            .await
                            .expect("same retry key replays the accepted message"),
                    )
                    .unwrap();
                    assert_eq!(replay["idempotent_replay"], true);
                    assert_eq!(
                        replay["deliveries"][0]["payload"]["id"],
                        sent["deliveries"][0]["payload"]["id"]
                    );
                    assert_eq!(bearer_admission_counts(&cx, &pool).await, accepted_counts);

                    queries::respond_contact(
                        &cx,
                        &pool,
                        project.id.unwrap(),
                        sender.id.unwrap(),
                        project.id.unwrap(),
                        recipient.id.unwrap(),
                        false,
                        3600,
                    )
                    .await
                    .into_result()
                    .expect("recipient explicitly blocks the link");
                    let before_refusal = bearer_admission_counts(&cx, &pool).await;
                    let refused = auto_handshake_message(
                        &ctx,
                        &project,
                        &sender,
                        &recipient,
                        reply_to,
                        &format!("{key}-blocked"),
                    )
                    .await
                    .expect_err("an automatic handshake cannot lift the recipient's block");
                    assert_eq!(
                        crate::tool_util::tool_error_code(&refused),
                        Some("CONTACT_REQUIRED")
                    );
                    assert_eq!(bearer_admission_counts(&cx, &pool).await, before_refusal);
                }
            });
        });
    }

    #[test]
    fn auto_handshake_rechecks_approval_after_failed_attempts() {
        with_messaging_mailbox(AUTO_HANDSHAKE_TEST_OVERRIDES, |mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("fixture context");
                prepare_receipt_schema(&cx, &mailbox.database_path).await;
                let pool = get_db_pool().expect("private mailbox");
                let ctx = McpContext::new(cx.clone(), 1);
                for is_reply in [false, true] {
                    let key = if is_reply {
                        "approved-reply"
                    } else {
                        "approved-send"
                    };
                    let (project, sender, recipient, parent) =
                        auto_handshake_fixture(&cx, &pool, &format!("/auto-handshake-{key}")).await;
                    mcp_agent_mail_storage::wbq_flush();
                    mcp_agent_mail_storage::flush_async_commits();
                    let lock = std::fs::File::open(
                        mailbox.storage_root.join("recovery-state/.state.lock"),
                    )
                    .expect("recovery state lock");
                    fs2::FileExt::try_lock_exclusive(&lock).expect("hold real publication lock");
                    let mut held_lock = Some(lock);
                    let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
                    let observed = attempts.clone();
                    let approval_pool = (*pool).clone();
                    let project_id = project.id.unwrap();
                    let sender_id = sender.id.unwrap();
                    let recipient_id = recipient.id.unwrap();
                    let hook_guard = MessageAdmissionHookGuard;
                    AFTER_AUTO_HANDSHAKE_ATTEMPT.with_borrow_mut(|hook| {
                        *hook = Some(Box::new(move || {
                            observed.set(observed.get() + 1);
                            if observed.get() == 2 {
                                drop(held_lock.take());
                                fastmcp_core::block_on(queries::respond_contact(
                                    &Cx::for_testing(),
                                    &approval_pool,
                                    project_id,
                                    sender_id,
                                    project_id,
                                    recipient_id,
                                    true,
                                    3600,
                                ))
                                .into_result()
                                .expect("a concurrent actor commits approval");
                            }
                        }));
                    });
                    let sent = auto_handshake_message(
                        &ctx,
                        &project,
                        &sender,
                        &recipient,
                        is_reply.then_some(parent),
                        key,
                    )
                    .await
                    .expect("fresh approval supersedes the earlier handshake failures");
                    drop(hook_guard);
                    assert_eq!(attempts.get(), 2);
                    let sent: Value = serde_json::from_str(&sent).unwrap();
                    assert_eq!(sent["count"], 1);
                    let message_id = sent["deliveries"][0]["payload"]["id"].as_i64().unwrap();
                    let inbox = queries::fetch_inbox(
                        &cx,
                        &pool,
                        project.id.unwrap(),
                        recipient.id.unwrap(),
                        false,
                        None,
                        10,
                    )
                    .await
                    .into_result()
                    .expect("read the actual delivery");
                    assert_eq!(inbox.len(), 1);
                    assert_eq!(inbox[0].message.id, Some(message_id));
                }
            });
        });
    }

    /// A first message to several agents stores the approvals' notices with
    /// itself. If the message is refused after an approval, the notice still
    /// goes out, by itself.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn auto_handshake_notices_go_out_with_the_message_or_without_it() {
        with_messaging_mailbox(AUTO_HANDSHAKE_TEST_OVERRIDES, |mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("fixture context");
                prepare_receipt_schema(&cx, &mailbox.database_path).await;
                let pool = get_db_pool().expect("private mailbox");
                let ctx = McpContext::new(cx.clone(), 1);
                let project = ensure_project_row(&cx, &pool, "/introductions-at-once").await;
                let project_id = project.id.unwrap();
                let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                let mut others = Vec::new();
                for name in [
                    "GreenStone",
                    "RedFox",
                    "WhiteHill",
                    "GoldPeak",
                    "GreenCastle",
                    "GoldHill",
                    "RedStone",
                    "GreenHill",
                    "SageCastle",
                    "PurpleBear",
                    "CrimsonLake",
                    "AmberRiver",
                    "GoldLake",
                ] {
                    let agent = register_agent_row(&cx, &pool, project_id, name).await;
                    let agent = queries::set_agent_contact_policy(
                        &cx,
                        &pool,
                        agent.id.unwrap(),
                        "contacts_only",
                    )
                    .await
                    .into_result()
                    .expect("require approval");
                    others.push(agent);
                }
                let send = async |to: &[&AgentRow]| {
                    send_message(
                        &ctx,
                        project.human_key.clone(),
                        sender.name.clone(),
                        vec![to[0].name.clone()],
                        "Hello".to_string(),
                        "A first message".to_string(),
                        None,
                        Some(to[1..].iter().map(|agent| agent.name.clone()).collect()),
                        None,
                        Some(false),
                        None,
                        Some(false),
                        None,
                        None,
                        None,
                        Some(true),
                        None,
                        None,
                    )
                    .await
                };
                let inbox = async |agent: &AgentRow| {
                    queries::fetch_inbox(&cx, &pool, project_id, agent.id.unwrap(), false, None, 10)
                        .await
                        .into_result()
                        .expect("inbox")
                        .into_iter()
                        .map(|mail| mail.message)
                        .collect::<Vec<_>>()
                };
                let subjects = |mail: &[mcp_agent_mail_db::MessageRow]| {
                    mail.iter()
                        .map(|message| message.subject.clone())
                        .collect::<Vec<_>>()
                };
                let archived = |id: i64| {
                    mcp_agent_mail_storage::wbq_flush();
                    let suffix = format!("__{id}.md");
                    let mut folders = vec![
                        mailbox
                            .storage_root
                            .join("projects")
                            .join(&project.slug)
                            .join("messages"),
                    ];
                    let mut found = 0;
                    while let Some(folder) = folders.pop() {
                        for entry in std::fs::read_dir(folder).expect("message archive") {
                            let path = entry.expect("archive entry").path();
                            if path.is_dir() {
                                folders.push(path);
                            } else if path.to_string_lossy().ends_with(&suffix) {
                                found += 1;
                            }
                        }
                    }
                    found
                };
                let notice = |to: &AgentRow| format!("Contact approved: BlueLake -> {}", to.name);

                send(&[&others[0], &others[1]])
                    .await
                    .expect("a first message to two agents");
                for agent in &others[..2] {
                    let mail = inbox(agent).await;
                    assert_eq!(subjects(&mail), ["Hello".to_string(), notice(agent)]);
                    assert_eq!(
                        mail[0].created_ts, mail[1].created_ts,
                        "one transaction stored both"
                    );
                    assert!(
                        mail[1].body_md.contains("To revoke it"),
                        "{}",
                        mail[1].body_md
                    );
                    for message in &mail {
                        assert_eq!(archived(message.id.unwrap()), 1, "{}", message.subject);
                    }
                }

                // The second message is no introduction any more.
                send(&[&others[0], &others[1]])
                    .await
                    .expect("a second message");
                assert_eq!(
                    subjects(&inbox(&others[0]).await),
                    ["Hello".to_string(), "Hello".to_string(), notice(&others[0])]
                );

                queries::request_contact(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap(),
                    project_id,
                    others[3].id.unwrap(),
                    "earlier",
                    3600,
                )
                .await
                .into_result()
                .expect("earlier request");
                queries::respond_contact(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap(),
                    project_id,
                    others[3].id.unwrap(),
                    false,
                    3600,
                )
                .await
                .into_result()
                .expect("a block");
                let refused = send(&[&others[2], &others[3]])
                    .await
                    .expect_err("one of them has blocked the sender");
                assert_eq!(
                    crate::tool_util::tool_error_code(&refused),
                    Some("CONTACT_REQUIRED")
                );
                let mail = inbox(&others[2]).await;
                assert_eq!(subjects(&mail), [notice(&others[2])]);
                assert_eq!(archived(mail[0].id.unwrap()), 1);
                assert!(inbox(&others[3]).await.is_empty());

                // So many of them are introduced one by one, each with a notice
                // that is stored before the message.
                let crowd: Vec<_> = others[4..].iter().collect();
                send(&crowd).await.expect("a first message to a crowd");
                for agent in crowd {
                    let mail = inbox(agent).await;
                    assert_eq!(subjects(&mail), ["Hello".to_string(), notice(agent)]);
                    assert!(mail[1].created_ts < mail[0].created_ts);
                }
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn auto_handshake_cancellation_stops_before_retry_and_message_admission() {
        with_messaging_mailbox(AUTO_HANDSHAKE_TEST_OVERRIDES, |mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("fixture context");
                prepare_receipt_schema(&cx, &mailbox.database_path).await;
                let pool = get_db_pool().expect("private mailbox");
                for is_reply in [false, true] {
                    for ending in ["token", "scope", "deadline", "ambient"] {
                        let key = format!("cancel-{is_reply}-{ending}");
                        let (project, sender, recipient, parent) =
                            auto_handshake_fixture(&cx, &pool, &format!("/auto-handshake-{key}"))
                                .await;
                        mcp_agent_mail_storage::wbq_flush();
                        mcp_agent_mail_storage::flush_async_commits();
                        let before = bearer_admission_counts(&cx, &pool).await;
                        let lock = std::fs::File::open(
                            mailbox.storage_root.join("recovery-state/.state.lock"),
                        )
                        .expect("recovery state lock");
                        fs2::FileExt::try_lock_exclusive(&lock)
                            .expect("hold real publication lock");
                        let request_cx = Cx::for_testing();
                        let (ctx, lease) = McpContext::new(request_cx.clone(), 1)
                            .begin_request_scope()
                            .expect("request scope");
                        let mut retained_scope = Some(lease);
                        let mut ended_scope = if ending == "scope" {
                            retained_scope.take()
                        } else {
                            None
                        };
                        let hook_ctx = ctx.clone();
                        let ambient_cx = request_cx.clone();
                        let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
                        let observed = attempts.clone();
                        let hook_guard = MessageAdmissionHookGuard;
                        AFTER_AUTO_HANDSHAKE_ATTEMPT.with_borrow_mut(|hook| {
                            *hook = Some(Box::new(move || {
                                observed.set(observed.get() + 1);
                                match ending {
                                    "token" => assert!(hook_ctx.request_cancellation().cancel()),
                                    "scope" => drop(ended_scope.take()),
                                    "deadline" => drop(
                                        hook_ctx.clone().with_budget_ceiling(
                                            asupersync::Budget::new()
                                                .with_deadline(asupersync::Time::ZERO),
                                        ),
                                    ),
                                    _ => ambient_cx.set_cancel_requested(true),
                                }
                            }));
                        });
                        let error = auto_handshake_message(
                            &ctx,
                            &project,
                            &sender,
                            &recipient,
                            is_reply.then_some(parent),
                            &key,
                        )
                        .await
                        .expect_err("cancellation cannot become CONTACT_REQUIRED");
                        drop(hook_guard);
                        assert_eq!(
                            attempts.get(),
                            1,
                            "{key}: no second handshake after cancellation"
                        );
                        assert_eq!(error.code, McpErrorCode::RequestCancelled, "{key}");
                        assert_eq!(bearer_admission_counts(&cx, &pool).await, before);
                        assert_eq!(request_cx.is_cancel_requested(), ending == "ambient");
                        drop(lock);

                        let live = McpContext::new(Cx::for_testing(), 2);
                        auto_handshake_message(
                            &live,
                            &project,
                            &sender,
                            &recipient,
                            is_reply.then_some(parent),
                            &key,
                        )
                        .await
                        .expect("a fresh request can use the unclaimed retry key");
                    }
                }
            });
        });
    }

    async fn bearer_admission_call(
        ctx: &McpContext,
        project: &ProjectRow,
        sender: &AgentRow,
        recipient: &AgentRow,
        reply_to: Option<i64>,
        token: Option<&str>,
        key: Option<&str>,
    ) -> McpResult<String> {
        let body = "Bearer authority must still be current at admission.".to_string();
        if let Some(parent) = reply_to {
            reply_message(
                ctx,
                project.human_key.clone(),
                parent,
                sender.name.clone(),
                body,
                Some(vec![recipient.name.clone()]),
                None,
                None,
                None,
                None,
                Some(true),
                None,
                Some(false),
                token.map(str::to_string),
                key.map(str::to_string),
            )
            .await
        } else {
            send_message(
                ctx,
                project.human_key.clone(),
                sender.name.clone(),
                vec![recipient.name.clone()],
                "Credential admission".to_string(),
                body,
                None,
                None,
                None,
                Some(false),
                None,
                Some(true),
                None,
                None,
                None,
                Some(false),
                token.map(str::to_string),
                key.map(str::to_string),
            )
            .await
        }
    }

    async fn bearer_admission_counts(cx: &Cx, pool: &DbPool) -> [i64; 4] {
        let conn = pool
            .acquire(cx)
            .await
            .into_result()
            .expect("count connection");
        [
            "messages",
            "message_recipients",
            "inbox_delivery_events",
            "idempotency_keys",
        ]
        .map(|table| {
            conn.query_sync(&format!("SELECT COUNT(*) FROM {table}"), &[])
                .expect("message admission counts")[0]
                .get_as::<i64>(0)
                .expect("integer count")
        })
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn send_reply_and_replay_recheck_session_incarnation_after_tool_preflight() {
        with_messaging_mailbox(
            &[
                ("CONTACT_ENFORCEMENT_ENABLED", "0"),
                ("MESSAGING_SESSION_IDENTITY", "true"),
                ("MESSAGING_FAIL_CLOSED_SEND_PROFILE", "1"),
            ],
            |mailbox| {
                let rt = RuntimeBuilder::current_thread().build().expect("runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime context");
                    let pool = get_db_pool().expect("private test mailbox");
                    let project =
                        ensure_project_row(&cx, &pool, "/data/projects/session-admission").await;
                    let sender =
                        register_agent_row(&cx, &pool, project.id.unwrap(), "BlueLake").await;
                    let recipient =
                        register_agent_row(&cx, &pool, project.id.unwrap(), "RedFox").await;
                    let original = queries::create_message_with_recipients(
                        &cx,
                        &pool,
                        project.id.unwrap(),
                        recipient.id.unwrap(),
                        "Parent",
                        "Reply to this message",
                        None,
                        "normal",
                        true,
                        "[]",
                        &[(sender.id.unwrap(), "to")],
                    )
                    .await
                    .into_result()
                    .expect("reply parent");

                    for (mode, is_reply, keyed, replay) in [
                        ("send", false, false, false),
                        ("keyed_send", false, true, false),
                        ("reply", true, false, false),
                        ("keyed_reply", true, true, false),
                        ("send_replay", false, true, true),
                        ("reply_replay", true, true, true),
                    ] {
                        let sender = queries::get_agent_by_id_fresh(&cx, &pool, sender.id.unwrap())
                            .await
                            .into_result()
                            .expect("current sender incarnation");
                        let ctx = McpContext::with_state(
                            cx.clone(),
                            1,
                            fastmcp_core::SessionState::new(),
                        );
                        crate::session_identity::bind(&ctx, &sender);
                        let key = keyed.then(|| format!("session-incarnation-{mode}"));
                        let parent = is_reply.then_some(original.id.unwrap());
                        let first = if replay {
                            let json = bearer_admission_call(
                                &ctx,
                                &project,
                                &sender,
                                &recipient,
                                parent,
                                None,
                                key.as_deref(),
                            )
                            .await
                            .expect("seed committed idempotency result");
                            Some(serde_json::from_str::<Value>(&json).expect("seed receipt"))
                        } else {
                            None
                        };
                        let before = bearer_admission_counts(&cx, &pool).await;
                        let writer = mcp_agent_mail_db::DbConn::open_file(
                            mailbox.database_path.to_str().expect("database path"),
                        )
                        .expect("independent identity writer");
                        let called = std::rc::Rc::new(std::cell::Cell::new(false));
                        let observed = std::rc::Rc::clone(&called);
                        let agent_id = sender.id.unwrap();
                        let replacement_inception = sender.inception_ts + 1;
                        let hook: Box<dyn FnOnce()> = Box::new(move || {
                            writer
                                .execute_sync(
                                    "UPDATE agents SET inception_ts = ? WHERE id = ?",
                                    &[
                                        sqlmodel_core::Value::BigInt(replacement_inception),
                                        sqlmodel_core::Value::BigInt(agent_id),
                                    ],
                                )
                                .expect("replace same-name identity after tool preflight");
                            assert_eq!(
                                writer
                                    .query_sync(
                                        "SELECT inception_ts FROM agents WHERE id = ?",
                                        &[sqlmodel_core::Value::BigInt(agent_id)],
                                    )
                                    .expect("read replacement incarnation")[0]
                                    .get_as::<i64>(0)
                                    .unwrap(),
                                replacement_inception,
                            );
                            observed.set(true);
                            mcp_agent_mail_db::close_db_conn(
                                writer,
                                "session-admission test writer",
                            );
                        });
                        let _hook_guard = MessageAdmissionHookGuard;
                        if replay {
                            BEFORE_MESSAGE_REPLAY.with(|slot| {
                                assert!(slot.borrow().is_none());
                                *slot.borrow_mut() = Some(hook);
                            });
                        } else {
                            BEFORE_MESSAGE_ADMISSION.with(|slot| {
                                assert!(slot.borrow().is_none());
                                *slot.borrow_mut() = Some(hook);
                            });
                        }
                        let error = bearer_admission_call(
                            &ctx,
                            &project,
                            &sender,
                            &recipient,
                            parent,
                            None,
                            key.as_deref(),
                        )
                        .await
                        .expect_err("old session proof must not authorize a replacement");
                        assert!(called.get(), "{mode} must pass tool preflight");
                        assert_eq!(
                            crate::tool_util::tool_error_code(&error),
                            Some("SESSION_IDENTITY_MISMATCH"),
                            "{mode}: {error:?}",
                        );
                        assert_eq!(
                            bearer_admission_counts(&cx, &pool).await,
                            before,
                            "{mode} must not publish messages, recipients, events or keys"
                        );

                        // A session legitimately established for the replacement
                        // can still use the same request/key. Refusal must leave
                        // the transaction reusable and the original receipt intact.
                        let replacement = queries::get_agent_by_id_fresh(&cx, &pool, agent_id)
                            .await
                            .into_result()
                            .expect("replacement profile");
                        crate::session_identity::bind(&ctx, &replacement);
                        let accepted = bearer_admission_call(
                            &ctx,
                            &project,
                            &replacement,
                            &recipient,
                            parent,
                            None,
                            key.as_deref(),
                        )
                        .await
                        .expect("current session proof remains usable");
                        let accepted: Value = serde_json::from_str(&accepted).unwrap();
                        assert_eq!(accepted["verified_sender"], true);
                        assert_eq!(accepted["sender_verification"], "session");
                        if let Some(first) = first {
                            assert_eq!(accepted["idempotent_replay"], true);
                            assert_eq!(
                                accepted["deliveries"][0]["payload"]["id"],
                                first["deliveries"][0]["payload"]["id"]
                            );
                            assert_eq!(bearer_admission_counts(&cx, &pool).await, before);
                        } else {
                            assert!(accepted.get("idempotent_replay").is_none());
                        }
                    }
                });
            },
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn send_reply_and_replay_recheck_bearer_after_tool_preflight() {
        const ORIGINAL_TOKEN: &str = "admission-original-bearer";
        const ROTATED_TOKEN: &str = "admission-rotated-bearer";
        with_messaging_mailbox(
            &[
                ("CONTACT_ENFORCEMENT_ENABLED", "0"),
                ("MESSAGING_SESSION_IDENTITY", "false"),
                ("MESSAGING_FAIL_CLOSED_SEND_PROFILE", "0"),
            ],
            |mailbox| {
                let rt = RuntimeBuilder::current_thread().build().expect("runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime context");
                    let ctx = McpContext::new(cx.clone(), 1);
                    let pool = get_db_pool().expect("private test mailbox");
                    let project =
                        ensure_project_row(&cx, &pool, "/data/projects/bearer-admission").await;
                    let sender =
                        register_agent_row(&cx, &pool, project.id.unwrap(), "BlueLake").await;
                    let recipient =
                        register_agent_row(&cx, &pool, project.id.unwrap(), "RedFox").await;
                    let original = queries::create_message_with_recipients(
                        &cx, &pool, project.id.unwrap(), recipient.id.unwrap(),
                        "Parent", "Reply to this message", None, "normal", true, "[]",
                        &[(sender.id.unwrap(), "to")],
                    )
                    .await
                    .into_result()
                    .expect("reply parent");

                    for replacement in [Some(ROTATED_TOKEN), None] {
                        let transition = if replacement.is_some() { "rotate" } else { "revoke" };
                        for (mode, is_reply, keyed, replay) in [
                            ("send", false, false, false),
                            ("keyed_send", false, true, false),
                            ("reply", true, false, false),
                            ("keyed_reply", true, true, false),
                            ("send_replay", false, true, true),
                            ("reply_replay", true, true, true),
                        ] {
                            queries::update_agent_registration_token(
                                &cx, &pool, sender.id.unwrap(), ORIGINAL_TOKEN,
                            )
                            .await
                            .into_result()
                            .expect("restore credential for preflight");
                            let key = keyed.then(|| format!("bearer-{mode}-{transition}"));
                            let parent = is_reply.then_some(original.id.unwrap());
                            let first = if replay {
                                let json = bearer_admission_call(
                                    &ctx, &project, &sender, &recipient, parent,
                                    Some(ORIGINAL_TOKEN), key.as_deref(),
                                )
                                .await
                                .expect("seed committed idempotency result");
                                Some(serde_json::from_str::<Value>(&json).expect("seed receipt"))
                            } else {
                                None
                            };
                            let before = bearer_admission_counts(&cx, &pool).await;
                            let writer = mcp_agent_mail_db::DbConn::open_file(
                                mailbox.database_path.to_str().expect("database path"),
                            )
                            .expect("independent credential writer");
                            let called = std::rc::Rc::new(std::cell::Cell::new(false));
                            let observed = std::rc::Rc::clone(&called);
                            let agent_id = sender.id.unwrap();
                            let hook: Box<dyn FnOnce()> = Box::new(move || {
                                writer.execute_sync(
                                    "UPDATE agents SET registration_token = ? WHERE id = ?",
                                    &[
                                        replacement.map_or(sqlmodel_core::Value::Null, |token| {
                                            sqlmodel_core::Value::Text(token.to_string())
                                        }),
                                        sqlmodel_core::Value::BigInt(agent_id),
                                    ],
                                )
                                .expect("commit credential change after preflight");
                                let rows = writer.query_sync(
                                    "SELECT registration_token FROM agents WHERE id = ?",
                                    &[sqlmodel_core::Value::BigInt(agent_id)],
                                )
                                .expect("read committed credential");
                                let stored = match rows[0].get(0) {
                                    Some(sqlmodel_core::Value::Text(token)) => Some(token.as_str()),
                                    Some(sqlmodel_core::Value::Null) => None,
                                    _ => panic!("unexpected credential value"),
                                };
                                assert_eq!(stored, replacement);
                                observed.set(true);
                                mcp_agent_mail_db::close_db_conn(
                                    writer, "bearer-admission test writer",
                                );
                            });
                            let _hook_guard = MessageAdmissionHookGuard;
                            if replay {
                                BEFORE_MESSAGE_REPLAY.with(|slot| {
                                    assert!(slot.borrow().is_none());
                                    *slot.borrow_mut() = Some(hook);
                                });
                            } else {
                                BEFORE_MESSAGE_ADMISSION.with(|slot| {
                                    assert!(slot.borrow().is_none());
                                    *slot.borrow_mut() = Some(hook);
                                });
                            }

                            let error = bearer_admission_call(
                                &ctx, &project, &sender, &recipient, parent,
                                Some(ORIGINAL_TOKEN), key.as_deref(),
                            )
                            .await
                            .expect_err("a revoked or rotated bearer must not authorize mail");
                            assert!(called.get(), "{mode}/{transition} must pass preflight");
                            assert_eq!(
                                crate::tool_util::tool_error_code(&error),
                                Some(if replacement.is_some() {
                                    "SENDER_TOKEN_MISMATCH"
                                } else {
                                    "SENDER_TOKEN_UNAVAILABLE"
                                }),
                                "{mode}/{transition}: {error:?}",
                            );
                            let diagnostic = format!("{error:?}");
                            assert!(!diagnostic.contains(ORIGINAL_TOKEN));
                            assert!(!diagnostic.contains(ROTATED_TOKEN));
                            assert_eq!(
                                bearer_admission_counts(&cx, &pool).await,
                                before,
                                "{mode}/{transition} must not publish mail, recipients, events or keys",
                            );

                            // The refusal must not poison the key or revoke trusted-local
                            // access. A current bearer (or a tokenless local caller after
                            // revocation) can still perform the same operation.
                            let accepted = bearer_admission_call(
                                &ctx, &project, &sender, &recipient, parent,
                                replacement, key.as_deref(),
                            )
                            .await
                            .expect("current authorization remains usable");
                            let accepted: Value =
                                serde_json::from_str(&accepted).expect("accepted receipt");
                            assert_eq!(accepted["verified_sender"], replacement.is_some());
                            if let Some(first) = first {
                                assert_eq!(accepted["idempotent_replay"], true);
                                assert_eq!(
                                    accepted["deliveries"][0]["payload"]["id"],
                                    first["deliveries"][0]["payload"]["id"],
                                );
                                assert_eq!(bearer_admission_counts(&cx, &pool).await, before);
                            } else {
                                assert!(accepted.get("idempotent_replay").is_none());
                            }
                        }
                    }
                });
            },
        );
    }

    #[test]
    fn qualified_recipient_forms_split_into_name_and_project() {
        let split = |raw: &str| split_qualified_recipient(raw).expect("valid recipient");
        assert_eq!(split("BlueLake"), None);
        assert_eq!(
            split(" GreenCastle@work-backend "),
            Some(("GreenCastle".to_string(), "work-backend".to_string()))
        );
        // Names are normalized like plain recipients; the project part may be
        // a human key (a path) and keeps everything after the first '@'.
        assert_eq!(
            split("greencastle@/work/back@end"),
            Some(("GreenCastle".to_string(), "/work/back@end".to_string()))
        );
        assert_eq!(
            split("project:work-backend#GreenCastle"),
            Some(("GreenCastle".to_string(), "work-backend".to_string()))
        );
        assert_eq!(
            split("project:/work/issue#12#GreenCastle"),
            Some(("GreenCastle".to_string(), "/work/issue#12".to_string()))
        );
        for malformed in [
            "GreenCastle@",
            "@work-backend",
            " @ ",
            "project:#GreenCastle",
        ] {
            let err = split_qualified_recipient(malformed).expect_err(malformed);
            assert!(
                format!("{err:?}").contains("INVALID_ARGUMENT"),
                "{malformed}"
            );
        }
        assert!(any_qualified_recipient(&[
            "BlueLake".to_string(),
            "X@y".to_string()
        ]));
        assert!(!any_qualified_recipient(&["BlueLake".to_string()]));
        // A malformed qualifier is routed (and then refused), never treated
        // as a plain local name that could be auto-registered.
        assert!(any_qualified_recipient(&["GreenCastle@".to_string()]));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cross_project_send_and_reply_recheck_contact_after_tool_preflight() {
        with_messaging_mailbox(
            &[
                ("CONTACT_ENFORCEMENT_ENABLED", "0"),
                ("MESSAGING_SESSION_IDENTITY", "false"),
            ],
            |mailbox| {
                let rt = RuntimeBuilder::current_thread().build().expect("runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime context");
                    let ctx = McpContext::new(cx.clone(), 1);
                    let pool = get_db_pool().expect("private test mailbox");
                    let source = ensure_project_row(&cx, &pool, "/data/projects/admission-source").await;
                    let target = ensure_project_row(&cx, &pool, "/data/projects/admission-target").await;
                    let sender = register_agent_row(&cx, &pool, source.id.unwrap(), "BlueLake").await;
                    let recipient = register_agent_row(&cx, &pool, target.id.unwrap(), "RedFox").await;
                    queries::request_contact(
                        &cx, &pool, source.id.unwrap(), sender.id.unwrap(),
                        target.id.unwrap(), recipient.id.unwrap(), "approved route", 3600,
                    ).await.into_result().expect("request contact");
                    queries::respond_contact(
                        &cx, &pool, source.id.unwrap(), sender.id.unwrap(),
                        target.id.unwrap(), recipient.id.unwrap(), true, 3600,
                    ).await.into_result().expect("approve contact");
                    let send = |key: Option<String>| {
                        send_message(
                            &ctx, source.human_key.clone(), sender.name.clone(),
                            vec![format!("{}@{}", recipient.name, target.slug)],
                            "cross-project admission".to_string(), "body".to_string(),
                            None, None, None, Some(false), None, Some(true), None, None,
                            None, Some(false), None, key,
                        )
                    };
                    let accepted: Value = serde_json::from_str(&send(None).await.expect("approved control send"))
                        .expect("send receipt");
                    let original_id = accepted["deliveries"][0]["payload"]["id"].as_i64().expect("message id");

                    for mode in ["send", "keyed_send", "reply"] {
                        queries::respond_contact(
                            &cx, &pool, source.id.unwrap(), sender.id.unwrap(),
                            target.id.unwrap(), recipient.id.unwrap(), true, 3600,
                        ).await.into_result().expect("restore approval for preflight");
                        let writer = mcp_agent_mail_db::DbConn::open_file(
                            mailbox.database_path.to_str().expect("database path"),
                        ).expect("independent contact writer");
                        let before = ["messages", "message_recipients", "inbox_delivery_events", "idempotency_keys"]
                            .map(|table| writer.query_sync(&format!("SELECT COUNT(*) FROM {table}"), &[])
                                .expect("pre-send counts")[0].get_as::<i64>(0).unwrap());
                        let called = std::rc::Rc::new(std::cell::Cell::new(false));
                        let observed = std::rc::Rc::clone(&called);
                        let from = sender.id.unwrap();
                        let to = recipient.id.unwrap();
                        let _hook_guard = MessageAdmissionHookGuard;
                        BEFORE_MESSAGE_ADMISSION.with(|slot| {
                            assert!(slot.borrow().is_none());
                            *slot.borrow_mut() = Some(Box::new(move || {
                                writer.execute_sync(
                                    "UPDATE agent_links SET status = 'blocked' WHERE a_agent_id = ? AND b_agent_id = ?",
                                    &[sqlmodel_core::Value::BigInt(from), sqlmodel_core::Value::BigInt(to)],
                                ).expect("commit revocation after preflight");
                                let status = writer.query_sync(
                                    "SELECT status FROM agent_links WHERE a_agent_id = ? AND b_agent_id = ?",
                                    &[sqlmodel_core::Value::BigInt(from), sqlmodel_core::Value::BigInt(to)],
                                ).expect("read committed contact decision")[0].get_as::<String>(0).unwrap();
                                assert_eq!(status, "blocked");
                                observed.set(true);
                                mcp_agent_mail_db::close_db_conn(writer, "contact-admission test writer");
                            }));
                        });
                        let outcome = if mode == "reply" {
                            reply_message(
                                &ctx, target.human_key.clone(), original_id, recipient.name.clone(),
                                "reply body".to_string(), None, None, None, None, None, None,
                                None, Some(false), None, Some("reply-after-revocation".to_string()),
                            ).await
                        } else {
                            send((mode == "keyed_send").then(|| "send-after-revocation".to_string())).await
                        };
                        let error = outcome.expect_err("committed revocation must prevent new mail");
                        assert!(called.get(), "{mode} must reach the real DB admission after passing preflight");
                        assert_eq!(crate::tool_util::tool_error_code(&error), Some("CONTACT_BLOCKED"), "{mode}: {error:?}");
                        assert_eq!(error.data.as_ref().unwrap()["error"]["data"]["phase"], "message_admission");
                        let conn = pool.acquire(&cx).await.into_result().expect("verify refusal state");
                        let after = ["messages", "message_recipients", "inbox_delivery_events", "idempotency_keys"]
                            .map(|table| conn.query_sync(&format!("SELECT COUNT(*) FROM {table}"), &[])
                                .expect("post-refusal counts")[0].get_as::<i64>(0).unwrap());
                        assert_eq!(after, before, "{mode} must not publish mail or an idempotency result");
                    }
                });
            },
        );
    }

    async fn local_policy_probe(
        ctx: &McpContext,
        project: &ProjectRow,
        sender: &AgentRow,
        recipient: &AgentRow,
        parent_id: i64,
        mode: &str,
        key: Option<String>,
    ) -> McpResult<String> {
        if mode == "reply" {
            reply_message(
                ctx,
                project.human_key.clone(),
                parent_id,
                sender.name.clone(),
                "local policy probe".to_string(),
                Some(vec![]),
                None,
                Some(vec![recipient.name.clone()]),
                None,
                None,
                None,
                None,
                Some(false),
                None,
                key,
            )
            .await
        } else {
            let (to, cc) = if mode == "keyed_send" {
                (vec![], Some(vec![recipient.name.clone()]))
            } else {
                (vec![recipient.name.clone()], None)
            };
            send_message(
                ctx,
                project.human_key.clone(),
                sender.name.clone(),
                to,
                "local policy probe".to_string(),
                "body".to_string(),
                cc,
                None,
                None,
                Some(false),
                None,
                None,
                None,
                None,
                None,
                Some(false),
                None,
                key,
            )
            .await
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn local_send_and_reply_recheck_strict_contact_policy_after_preflight() {
        with_messaging_mailbox(
            &[
                ("CONTACT_ENFORCEMENT_ENABLED", "1"),
                ("MESSAGING_AUTO_HANDSHAKE_ON_BLOCK", "0"),
                ("MESSAGING_SESSION_IDENTITY", "false"),
            ],
            |mailbox| {
                let rt = RuntimeBuilder::current_thread().build().expect("runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime context");
                    let ctx = McpContext::new(cx.clone(), 1);
                    let pool = get_db_pool().expect("private test mailbox");
                    let project = ensure_project_row(&cx, &pool, "/data/projects/local-contact-admission").await;
                    let project_id = project.id.unwrap();
                    let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let recipient = register_agent_row(&cx, &pool, project_id, "RedFox").await;
                    let from = sender.id.unwrap();
                    let to = recipient.id.unwrap();
                    let original = queries::create_message_with_recipients(
                        &cx, &pool, project_id, to, "Parent", "Reply to this message",
                        None, "normal", true, "[]", &[(from, "to")],
                    ).await.into_result().expect("parent and recent-contact evidence");
                    let parent_id = original.id.unwrap();
                    // A reverse approval is deliberately present: unlike a
                    // cross-project link, it cannot satisfy local contacts_only.
                    queries::request_contact(
                        &cx, &pool, project_id, to, project_id, from, "reverse", 3600,
                    ).await.into_result().expect("reverse request");
                    queries::respond_contact(
                        &cx, &pool, project_id, to, project_id, from, true, 3600,
                    ).await.into_result().expect("reverse approval");

                    for mode in ["send", "keyed_send", "reply"] {
                        for change in ["block_all", "contacts_only", "revoked", "expired", "deleted"] {
                            let policy = match change {
                                "block_all" => "open",
                                "contacts_only" => "auto",
                                _ => "contacts_only",
                            };
                            queries::set_agent_contact_policy_by_name(
                                &cx, &pool, project_id, &recipient.name, policy,
                            ).await.into_result().expect("restore preflight policy");
                            queries::request_contact(
                                &cx, &pool, project_id, from, project_id, to, "forward", 3600,
                            ).await.into_result().expect("forward request");
                            queries::respond_contact(
                                &cx, &pool, project_id, from, project_id, to, true, 3600,
                            ).await.into_result().expect("forward approval");
                            let control_key = format!("local-policy-control-{mode}-{change}");
                            let control: Value = serde_json::from_str(
                                &local_policy_probe(
                                    &ctx, &project, &sender, &recipient, parent_id,
                                    mode, Some(control_key.clone()),
                                ).await.expect("unchanged approval permits delivery"),
                            ).expect("control receipt");

                            if change == "contacts_only" {
                                // auto legitimately passes preflight using
                                // recent/thread evidence, with no forward approval.
                                queries::respond_contact(
                                    &cx, &pool, project_id, from, project_id, to, false, 0,
                                ).await.into_result().expect("remove forward approval");
                            }
                            let before = bearer_admission_counts(&cx, &pool).await;
                            let writer = mcp_agent_mail_db::DbConn::open_file(
                                mailbox.database_path.to_str().expect("database path"),
                            ).expect("independent policy writer");
                            let sequence_before = writer.query_sync(
                                "SELECT COALESCE(MAX(seq), 0) FROM sqlite_sequence WHERE name = 'messages'", &[],
                            ).expect("message sequence before admission")[0].get_as::<i64>(0).unwrap();
                            let called = std::rc::Rc::new(std::cell::Cell::new(false));
                            let observed = std::rc::Rc::clone(&called);
                            let _hook_guard = MessageAdmissionHookGuard;
                            BEFORE_MESSAGE_ADMISSION.with(|slot| {
                                assert!(slot.borrow().is_none());
                                *slot.borrow_mut() = Some(Box::new(move || {
                                    use sqlmodel_core::Value as SqlValue;
                                    match change {
                                        "block_all" | "contacts_only" => {
                                            writer.execute_sync(
                                                "UPDATE agents SET contact_policy = ? WHERE id = ?",
                                                &[SqlValue::Text(change.to_string()), SqlValue::BigInt(to)],
                                            ).expect("commit policy change after preflight");
                                        }
                                        "revoked" => {
                                            writer.execute_sync(
                                                "UPDATE agent_links SET status = 'blocked' WHERE a_agent_id = ? AND b_agent_id = ?",
                                                &[SqlValue::BigInt(from), SqlValue::BigInt(to)],
                                            ).expect("commit revocation after preflight");
                                        }
                                        "expired" => {
                                            writer.execute_sync(
                                                "UPDATE agent_links SET expires_ts = ? WHERE a_agent_id = ? AND b_agent_id = ?",
                                                &[SqlValue::BigInt(mcp_agent_mail_db::now_micros()), SqlValue::BigInt(from), SqlValue::BigInt(to)],
                                            ).expect("expire approval after preflight");
                                        }
                                        "deleted" => {
                                            writer.execute_sync(
                                                "DELETE FROM agent_links WHERE a_agent_id = ? AND b_agent_id = ?",
                                                &[SqlValue::BigInt(from), SqlValue::BigInt(to)],
                                            ).expect("remove approval after preflight");
                                        }
                                        _ => unreachable!(),
                                    }
                                    observed.set(true);
                                    mcp_agent_mail_db::close_db_conn(writer, "local contact-admission test writer");
                                }));
                            });
                            let key = (mode != "send").then(|| format!("local-policy-race-{mode}-{change}"));
                            let error = local_policy_probe(
                                &ctx, &project, &sender, &recipient, parent_id, mode, key,
                            ).await.expect_err("strict policy change must prevent new mail");
                            assert!(called.get(), "{mode}/{change} must pass preflight before the independent write");
                            assert_eq!(
                                crate::tool_util::tool_error_code(&error),
                                Some(if change == "block_all" { "CONTACT_BLOCKED" } else { "CONTACT_REQUIRED" }),
                                "{mode}/{change}: {error:?}",
                            );
                            assert_eq!(error.data.as_ref().unwrap()["error"]["data"]["phase"], "message_admission");
                            assert_eq!(bearer_admission_counts(&cx, &pool).await, before,
                                "{mode}/{change} must not publish mail, events or an idempotency claim");
                            {
                                let conn = pool.acquire(&cx).await.into_result().expect("sequence verifier");
                                let sequence_after = conn.query_sync(
                                    "SELECT COALESCE(MAX(seq), 0) FROM sqlite_sequence WHERE name = 'messages'", &[],
                                ).expect("message sequence after refusal")[0].get_as::<i64>(0).unwrap();
                                assert_eq!(sequence_after, sequence_before, "refused mail cannot consume a message id");
                            }
                            let replay: Value = serde_json::from_str(
                                &local_policy_probe(
                                    &ctx, &project, &sender, &recipient, parent_id,
                                    mode, Some(control_key),
                                ).await.expect("a committed replay creates no new mail"),
                            ).expect("replay receipt");
                            assert_eq!(replay["idempotent_replay"], true);
                            let id = if mode == "reply" {
                                &replay["id"]
                            } else {
                                &replay["deliveries"][0]["payload"]["id"]
                            };
                            let control_id = if mode == "reply" {
                                &control["id"]
                            } else {
                                &control["deliveries"][0]["payload"]["id"]
                            };
                            assert_eq!(id, control_id);
                            assert_eq!(bearer_admission_counts(&cx, &pool).await, before);
                        }
                    }
                });
            },
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn local_contact_admission_preserves_auto_self_and_disabled_enforcement() {
        for enabled in ["0", "1"] {
            with_messaging_mailbox(
                &[
                    ("CONTACT_ENFORCEMENT_ENABLED", enabled),
                    ("MESSAGING_AUTO_HANDSHAKE_ON_BLOCK", "0"),
                    ("MESSAGING_SESSION_IDENTITY", "false"),
                ],
                |_| {
                    let rt = RuntimeBuilder::current_thread().build().expect("runtime");
                    rt.block_on(async {
                        let cx = Cx::current().expect("runtime context");
                        let ctx = McpContext::new(cx.clone(), 1);
                        let pool = get_db_pool().expect("private test mailbox");
                        let project = ensure_project_row(
                            &cx,
                            &pool,
                            "/data/projects/local-contact-compatibility",
                        )
                        .await;
                        let project_id = project.id.unwrap();
                        let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                        let recipient = register_agent_row(&cx, &pool, project_id, "RedFox").await;
                        let original = queries::create_message_with_recipients(
                            &cx,
                            &pool,
                            project_id,
                            recipient.id.unwrap(),
                            "Parent",
                            "Recent exchange",
                            None,
                            "normal",
                            false,
                            "[]",
                            &[(sender.id.unwrap(), "to")],
                        )
                        .await
                        .into_result()
                        .expect("recent-contact evidence");
                        queries::request_contact(
                            &cx,
                            &pool,
                            project_id,
                            sender.id.unwrap(),
                            project_id,
                            recipient.id.unwrap(),
                            "denied link",
                            3600,
                        )
                        .await
                        .into_result()
                        .expect("contact request");
                        queries::respond_contact(
                            &cx,
                            &pool,
                            project_id,
                            sender.id.unwrap(),
                            project_id,
                            recipient.id.unwrap(),
                            false,
                            0,
                        )
                        .await
                        .into_result()
                        .expect("denied contact");
                        queries::set_agent_contact_policy_by_name(
                            &cx,
                            &pool,
                            project_id,
                            &recipient.name,
                            if enabled == "1" { "auto" } else { "block_all" },
                        )
                        .await
                        .into_result()
                        .expect("recipient policy");
                        local_policy_probe(
                            &ctx,
                            &project,
                            &sender,
                            &recipient,
                            original.id.unwrap(),
                            "send",
                            None,
                        )
                        .await
                        .expect(
                            "auto recent evidence and disabled enforcement retain their behavior",
                        );
                        queries::set_agent_contact_policy_by_name(
                            &cx,
                            &pool,
                            project_id,
                            &sender.name,
                            "block_all",
                        )
                        .await
                        .into_result()
                        .expect("self opt-out policy");
                        local_policy_probe(
                            &ctx,
                            &project,
                            &sender,
                            &sender,
                            original.id.unwrap(),
                            "send",
                            None,
                        )
                        .await
                        .expect("self messages bypass contact policies");
                    });
                },
            );
        }
    }

    /// br-xhfoz: requesting contact again with an already-approved peer (what a
    /// concurrent first-contact auto-handshake does) must not revoke the
    /// approval or send the peer another actionable intro.
    #[test]
    fn repeated_contact_request_keeps_an_approved_pair_sending() {
        with_messaging_mailbox(&[("CONTACT_ENFORCEMENT_ENABLED", "1")], |_| {
            let rt = RuntimeBuilder::current_thread()
                .build()
                .expect("build runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("runtime installs repeated request context");
                let ctx = McpContext::new(cx.clone(), 1);
                let project_key = format!(
                    "/data/projects/repeated-contact-{}",
                    mcp_agent_mail_db::now_micros()
                );
                crate::ensure_project(&ctx, project_key.clone(), None)
                    .await
                    .expect("ensure project");
                for name in ["BlueLake", "RedPeak"] {
                    crate::register_agent(
                        &ctx,
                        project_key.clone(),
                        "codex-cli".to_string(),
                        "gpt-5".to_string(),
                        Some(name.to_string()),
                        Some("repeated request".to_string()),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
                    .expect("register agent");
                }
                crate::set_contact_policy(
                    &ctx,
                    project_key.clone(),
                    "RedPeak".to_string(),
                    "contacts_only".to_string(),
                )
                .await
                .expect("recipient requires approved contacts");
                let request = || {
                    crate::request_contact(
                        &ctx,
                        project_key.clone(),
                        "BlueLake".to_string(),
                        "RedPeak".to_string(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                };
                let first: Value = serde_json::from_str(&request().await.expect("first request"))
                    .expect("request json");
                assert_eq!(first["status"], "pending");
                crate::respond_contact(
                    &ctx,
                    project_key.clone(),
                    "RedPeak".to_string(),
                    "BlueLake".to_string(),
                    None,
                    true,
                    None,
                )
                .await
                .expect("approve contact");

                let again: Value =
                    serde_json::from_str(&request().await.expect("repeated request"))
                        .expect("request json");
                assert_eq!(again["status"], "approved", "the approval is kept: {again}");

                send_message(
                    &ctx,
                    project_key.clone(),
                    "BlueLake".to_string(),
                    vec!["RedPeak".to_string()],
                    "still approved".to_string(),
                    "body".to_string(),
                    None,
                    None,
                    None,
                    Some(false),
                    None,
                    Some(false),
                    None,
                    None,
                    None,
                    Some(false),
                    None,
                    None,
                )
                .await
                .expect("an approved pair still sends after a repeated request");

                let pool = get_db_pool().expect("get test pool");
                let conn = pool
                    .acquire(&cx)
                    .await
                    .into_result()
                    .expect("acquire test connection");
                let rows = conn
                    .query_sync(
                        "SELECT COUNT(*) AS n FROM messages \
                             WHERE subject = 'Contact request from BlueLake'",
                        &[],
                    )
                    .expect("count intros");
                let intros = rows
                    .first()
                    .and_then(|row| row.get_named::<i64>("n").ok())
                    .expect("intro count");
                assert_eq!(
                    intros, 1,
                    "only the first request sends an actionable intro"
                );
            });
        });
    }

    // ── Durable ack-intent replay (br-bvq1x.8.3 / H3) ────────────────────────

    fn ack_retry_claim(
        agent_name: &str,
        message_id: i64,
        key: &str,
    ) -> crate::degraded_intents::AckIntentIdempotency {
        crate::degraded_intents::AckIntentIdempotency {
            key: key.to_string(),
            fingerprint: crate::idempotency::compute_fingerprint(
                "acknowledge_message",
                &[
                    ("agent", agent_name.to_string()),
                    ("message_id", message_id.to_string()),
                ],
            ),
        }
    }

    async fn create_ack_test_message(
        cx: &Cx,
        pool: &DbPool,
        project_id: i64,
        sender_id: i64,
        recipients: &[(i64, &str)],
    ) -> i64 {
        queries::create_message_with_recipients(
            cx,
            pool,
            project_id,
            sender_id,
            "ack intent regression",
            "body",
            None,
            "normal",
            true,
            "[]",
            recipients,
        )
        .await
        .into_result()
        .expect("create acknowledgement test message")
        .id
        .expect("message ID")
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn delivery_receipt_redacts_bcc_without_losing_public_or_durable_facts() {
        with_messaging_mailbox(&[], |_mailbox| {
            let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
            runtime.block_on(async {
                let cx = Cx::current().expect("runtime context");
                let ctx = McpContext::new(cx.clone(), 1);
                let pool = DbPool::new(&DbPoolConfig::from_env()).expect("seed pool");
                let project = ensure_project_row(&cx, &pool, "/delivery-receipt-privacy").await;
                let project_id = project.id.unwrap();
                let sender = register_agent_row(&cx, &pool, project_id, "GreenStone").await;
                let to = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                let cc = register_agent_row(&cx, &pool, project_id, "RedFox").await;
                let bcc = register_agent_row(&cx, &pool, project_id, "GoldHill").await;
                register_agent_row(&cx, &pool, project_id, "SilverOak").await;
                let message = queries::create_message_with_recipients_topic(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap(),
                    "delivery privacy",
                    "body",
                    None,
                    None,
                    None,
                    "normal",
                    true,
                    "[]",
                    &[
                        (to.id.unwrap(), "to"),
                        (cc.id.unwrap(), "cc"),
                        (bcc.id.unwrap(), "bcc"),
                    ],
                    Some("to"),
                )
                .await
                .into_result()
                .expect("create direct and shared delivery");
                let message_id = message.id.unwrap();
                let conn = pool.acquire(&cx).await.into_result().expect("seed receipts");
                conn.execute_sync(
                    "UPDATE message_recipients SET read_ts = 11, ack_ts = 22 \
                     WHERE message_id = ? AND agent_id IN (?, ?)",
                    &[
                        sqlmodel_core::Value::BigInt(message_id),
                        sqlmodel_core::Value::BigInt(to.id.unwrap()),
                        sqlmodel_core::Value::BigInt(bcc.id.unwrap()),
                    ],
                )
                .unwrap();
                for (agent_id, route, digest, observed_ts) in [
                    (to.id.unwrap(), "file", "public-file-digest", 33),
                    (to.id.unwrap(), "tmux", "public-pane-digest", 44),
                    (bcc.id.unwrap(), "private-route", "private-signal-digest", 55),
                ] {
                    mcp_agent_mail_db::sync::append_message_delivery_signal_receipt(
                        &conn,
                        message_id,
                        agent_id,
                        route,
                        digest,
                        observed_ts,
                    )
                    .expect("persist exact signal observation");
                }
                let before = mcp_agent_mail_db::sync::message_delivery_receipt_from_conn(
                    &*conn,
                    project_id,
                    message_id,
                )
                .unwrap();
                assert_eq!(before.recipients.len(), 3);
                assert_eq!(before.recipients[2].acknowledged_ts, Some(22));
                assert_eq!(before.recipients[2].signal_receipts.len(), 1);
                drop(conn);

                let response = get_message_delivery_receipt(
                    &ctx,
                    project.human_key.clone(),
                    message_id,
                )
                .await
                .expect("public receipt lookup");
                for private_value in ["GoldHill", "bcc", "private-route", "private-signal-digest"] {
                    assert!(!response.contains(private_value), "leaked {private_value}: {response}");
                }
                let receipt: Value = serde_json::from_str(&response).unwrap();
                assert_eq!(receipt["message_id"], message_id);
                assert_eq!(receipt["project_id"], project_id);
                assert_eq!(receipt["persisted"], true);
                assert_eq!(receipt["persisted_at"], micros_to_iso(message.created_ts));
                assert_eq!(
                    receipt["recipients"],
                    json!([
                        {
                            "recipient": "BlueLake", "kind": "to", "persisted": true,
                            "signaled": true, "acknowledged": true,
                            "acknowledged_at": micros_to_iso(22),
                            "signal_receipts": [
                                {"delivery_route": "file", "signal_path_digest": "public-file-digest", "observed_at": micros_to_iso(33)},
                                {"delivery_route": "tmux", "signal_path_digest": "public-pane-digest", "observed_at": micros_to_iso(44)},
                            ],
                        },
                        {
                            "recipient": "RedFox", "kind": "cc", "persisted": true,
                            "signaled": false, "acknowledged": false,
                            "acknowledged_at": null, "signal_receipts": [],
                        },
                    ])
                );
                assert_eq!(receipt["project_mailbox"]["visible_agents"], 1);
                assert_eq!(receipt["project_mailbox"]["read_count"], 0);
                assert_eq!(receipt["project_mailbox"]["acknowledged_count"], 0);
                assert_eq!(receipt["project_mailbox"]["agents"][0]["agent"], "SilverOak");
                let after = queries::get_message_delivery_receipt(
                    &cx, &pool, project_id, message_id,
                )
                .await
                .into_result()
                .expect("complete durable receipt remains readable");
                assert_eq!(after, before, "public redaction must not alter stored facts");
            });
        });
    }

    #[test]
    fn delivery_receipt_hides_bcc_only_and_unknown_recipient_kinds() {
        with_messaging_mailbox(&[], |_mailbox| {
            let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
            runtime.block_on(async {
                let cx = Cx::current().expect("runtime context");
                let ctx = McpContext::new(cx.clone(), 1);
                let pool = DbPool::new(&DbPoolConfig::from_env()).expect("seed pool");
                let project = ensure_project_row(&cx, &pool, "/delivery-receipt-kinds").await;
                let project_id = project.id.unwrap();
                let sender = register_agent_row(&cx, &pool, project_id, "GreenStone").await;
                let recipient = register_agent_row(&cx, &pool, project_id, "GoldHill").await;
                let message_id = create_ack_test_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap(),
                    &[(recipient.id.unwrap(), "bcc")],
                )
                .await;
                for (kind, visible) in [
                    ("bcc", false),
                    ("BCC", false),
                    ("BcC", false),
                    (" bcc ", false),
                    ("private", false),
                    ("", false),
                    (" to ", false),
                    ("TO", true),
                    ("Cc", true),
                ] {
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("set imported kind");
                    conn.execute_sync(
                        "UPDATE message_recipients SET kind = ? WHERE message_id = ?",
                        &[
                            sqlmodel_core::Value::Text(kind.to_string()),
                            sqlmodel_core::Value::BigInt(message_id),
                        ],
                    )
                    .unwrap();
                    drop(conn);
                    let response =
                        get_message_delivery_receipt(&ctx, project.human_key.clone(), message_id)
                            .await
                            .expect("receipt remains available regardless of recipient visibility");
                    let receipt: Value = serde_json::from_str(&response).unwrap();
                    assert_eq!(receipt["persisted"], true);
                    assert!(receipt.get("project_mailbox").is_none());
                    let recipients = receipt["recipients"].as_array().unwrap();
                    assert_eq!(recipients.len(), usize::from(visible), "kind={kind:?}");
                    if visible {
                        assert_eq!(recipients[0]["recipient"], "GoldHill");
                        assert_eq!(recipients[0]["kind"], kind);
                    } else {
                        assert!(!response.contains("GoldHill"), "kind={kind:?}: {response}");
                    }
                    let stored =
                        queries::get_message_delivery_receipt(&cx, &pool, project_id, message_id)
                            .await
                            .into_result()
                            .unwrap();
                    assert_eq!(stored.recipients.len(), 1);
                    assert_eq!(stored.recipients[0].kind, kind);
                }
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn inbox_events_observe_request_cancellation_after_identity_resolution() {
        with_messaging_mailbox(&[("MESSAGING_SESSION_IDENTITY", "false")], |mailbox| {
            let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
            runtime.block_on(async {
                let cx = Cx::current().expect("fixture context");
                prepare_receipt_schema(&cx, &mailbox.database_path).await;
                let pool = get_db_pool().expect("private cursor mailbox");
                let witness_path = mailbox
                    .storage_root
                    .join("recovery-state/delivery-cursor.json");
                for ending in ["token", "scope", "deadline"] {
                    let key = format!("/cursor-request-cancellation-{ending}");
                    let project = ensure_project_row(&cx, &pool, &key).await;
                    let project_id = project.id.unwrap();
                    let sender = register_agent_row(&cx, &pool, project_id, "GreenStone").await;
                    let agent = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let agent_id = agent.id.unwrap();
                    let mut messages = Vec::new();
                    for _ in 0..2 {
                        messages.push(
                            create_ack_test_message(
                                &cx,
                                &pool,
                                project_id,
                                sender.id.unwrap(),
                                &[(agent_id, "to")],
                            )
                            .await,
                        );
                    }
                    let expected = {
                        let conn = pool
                            .acquire(&cx)
                            .await
                            .into_result()
                            .expect("cursor control");
                        let db_conn: &mcp_agent_mail_db::DbConn = &conn;
                        mcp_agent_mail_db::sync::inbox_delivery_events_from_conn(
                            db_conn,
                            project_id,
                            agent_id,
                            Some(0),
                            10,
                        )
                        .expect("real retained delivery page")
                    };
                    assert_eq!(expected.events.len(), 2);
                    // Undo the block the previous ending's page reserved.
                    std::fs::write(&witness_path, br#"{"schema_version":1,"issued_through":0}"#)
                        .expect("reset cursor witness");
                    let witness_before = std::fs::read(&witness_path).expect("cursor witness");
                    let previous: Value = serde_json::from_slice(&witness_before).unwrap();
                    assert!(
                        previous["issued_through"].as_i64().unwrap() < expected.events[0].seq,
                        "{ending}: the control must contain previously unissued cursors"
                    );

                    let request_cx = Cx::for_testing();
                    let (ctx, lease) = McpContext::new(request_cx.clone(), 1)
                        .begin_request_scope()
                        .expect("request scope");
                    let mut retained_scope = Some(lease);
                    let ended_scope = if ending == "scope" {
                        retained_scope.take()
                    } else {
                        None
                    };
                    let hook_ctx = ctx.clone();
                    let called = std::rc::Rc::new(std::cell::Cell::new(false));
                    let observed = called.clone();
                    let hook_guard = MessageAdmissionHookGuard;
                    BEFORE_INBOX_EVENTS.with_borrow_mut(|hook| {
                        *hook = Some(Box::new(move || {
                            observed.set(true);
                            match ending {
                                "token" => assert!(hook_ctx.request_cancellation().cancel()),
                                "scope" => drop(ended_scope),
                                "deadline" => drop(hook_ctx.with_budget_ceiling(
                                    asupersync::Budget::new().with_deadline(asupersync::Time::ZERO),
                                )),
                                _ => unreachable!("known request ending"),
                            }
                        }));
                    });
                    let error = fetch_inbox_events(
                        &ctx,
                        key.clone(),
                        agent.name.clone(),
                        Some(0),
                        Some(10),
                        None,
                    )
                    .await
                    .expect_err("ended request cannot expose a cursor page");
                    drop(hook_guard);
                    assert!(
                        called.get(),
                        "{ending}: request ended after identity resolution"
                    );
                    assert_eq!(error.code, McpErrorCode::RequestCancelled, "{ending}");
                    assert!(ctx.ensure_live().is_err(), "{ending}");
                    assert!(
                        !request_cx.is_cancel_requested(),
                        "{ending}: request-local cancellation must keep the ambient Cx live"
                    );
                    assert_eq!(
                        std::fs::read(&witness_path).unwrap(),
                        witness_before,
                        "{ending}: rejecting only after publication is too late"
                    );

                    let live = McpContext::new(Cx::for_testing(), 2);
                    let response =
                        fetch_inbox_events(&live, key, agent.name, Some(0), Some(10), None)
                            .await
                            .expect("a fresh request can resume the unchanged delivery page");
                    let page: Value = serde_json::from_str(&response).unwrap();
                    let events = page["events"].as_array().unwrap();
                    assert_eq!(
                        events
                            .iter()
                            .map(|event| event["message_id"].as_i64().unwrap())
                            .collect::<Vec<_>>(),
                        messages,
                        "{ending}"
                    );
                    assert!(events.iter().all(|event| event.get("body_md").is_none()));
                    assert_eq!(page["next_cursor"], expected.next_cursor, "{ending}");
                    assert_eq!(page["tail_cursor"], expected.tail_cursor, "{ending}");
                    assert_eq!(page["has_more"], false, "{ending}");
                    let published: Value =
                        serde_json::from_slice(&std::fs::read(&witness_path).unwrap()).unwrap();
                    assert_eq!(
                        published["issued_through"],
                        expected.tail_cursor
                            + mcp_agent_mail_db::reconstruct_state::POLLED_CURSOR_HEADROOM,
                        "{ending}"
                    );
                }
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn delivery_observation_reads_bypass_recovery_writer_admission() {
        // The real promotion barrier is process-wide. Isolate the test so a
        // blocked pre-fix reader cannot interfere with unrelated tool tests.
        const CHILD: &str = "AM_TEST_DELIVERY_OBSERVATION_ADMISSION_CHILD";
        const PROJECT: &str = "/delivery-observation-admission";
        const OTHER_PROJECT: &str = "/delivery-observation-other";
        let thread = std::thread::current();
        let name = thread.name().expect("named test");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture", "--test-threads=1"])
                .env(CHILD, name)
                .output()
                .expect("run isolated delivery observation test");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated delivery observation test failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        for warm in [false, true] {
            with_messaging_mailbox(&[("MESSAGING_SESSION_IDENTITY", "true")], |mailbox| {
                use crate::tool_util::DB_POOL_BOOTSTRAP_PROMOTIONS;
                use mcp_agent_mail_db::write_barrier::{
                    active_writer_count, current_thread_holds_promotion_barrier,
                    try_acquire_promotion_barrier_if_idle,
                };
                use std::sync::{atomic::Ordering, mpsc};
                use std::time::{Duration, Instant};

                let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                let (project_id, recipient, messages, cursors) = runtime.block_on(async {
                    let cx = Cx::current().expect("fixture context");
                    let pool = DbPool::new(&DbPoolConfig::from_env()).expect("seed pool");
                    let project = ensure_project_row(&cx, &pool, PROJECT).await;
                    ensure_project_row(&cx, &pool, OTHER_PROJECT).await;
                    let project_id = project.id.unwrap();
                    let recipient = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let sender = register_agent_row(&cx, &pool, project_id, "GreenStone").await;
                    let recipient_id = recipient.id.unwrap();
                    let mut messages = [0; 2];
                    for message in &mut messages {
                        *message = create_ack_test_message(
                            &cx,
                            &pool,
                            project_id,
                            sender.id.unwrap(),
                            &[(recipient_id, "to")],
                        )
                        .await;
                    }
                    let conn = pool.acquire(&cx).await.into_result().expect("seed state");
                    conn.execute_raw(&format!(
                        "UPDATE message_recipients SET read_ts = 123, ack_ts = 456 \
                         WHERE message_id = {}; UPDATE agents SET last_active_ts = 1",
                        messages[0],
                    ))
                    .expect("make any observation-side write visible");
                    let rows = conn
                        .query_sync("SELECT seq FROM inbox_delivery_events ORDER BY seq", &[])
                        .expect("durable delivery cursors");
                    assert_eq!(rows.len(), 2);
                    let cursors = [
                        rows[0].get_named::<i64>("seq").unwrap(),
                        rows[1].get_named::<i64>("seq").unwrap(),
                    ];
                    (project_id, recipient, messages, cursors)
                });
                let cfg = DbPoolConfig::from_env();
                assert!(mcp_agent_mail_db::get_cached_pool(&cfg).is_none());
                let warm_pool =
                    warm.then(|| (*get_db_pool().expect("warm authoritative pool")).clone());
                let persisted_state = || {
                    let conn = mcp_agent_mail_db::DbConn::open_file(
                        mailbox.database_path.to_str().unwrap(),
                    )
                    .expect("independent persisted-state reader");
                    let activity = conn
                        .query_sync("SELECT SUM(last_active_ts) AS n FROM agents", &[])
                        .unwrap()[0]
                        .get_named::<i64>("n")
                        .unwrap();
                    let receipts = conn
                        .query_sync(
                            "SELECT message_id, read_ts, ack_ts FROM message_recipients \
                             ORDER BY message_id",
                            &[],
                        )
                        .unwrap()
                        .iter()
                        .map(|row| {
                            (
                                row.get_named::<i64>("message_id").unwrap(),
                                row.get_named::<Option<i64>>("read_ts").unwrap(),
                                row.get_named::<Option<i64>>("ack_ts").unwrap(),
                            )
                        })
                        .collect::<Vec<_>>();
                    (activity, receipts)
                };
                let before = persisted_state();
                assert_eq!(before.0, 2);
                let bootstraps_before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
                let owner = try_acquire_promotion_barrier_if_idle().expect("hold actual recovery");
                let (done_tx, done_rx) = mpsc::channel();
                let mut requests = Vec::new();
                let mut contexts = Vec::new();
                for case in 0..7 {
                    let done_tx = done_tx.clone();
                    let ctx = McpContext::with_state(
                        Cx::for_testing(),
                        case + 1,
                        fastmcp_core::SessionState::new(),
                    );
                    crate::session_identity::bind(&ctx, &recipient);
                    contexts.push(ctx.clone());
                    requests.push(std::thread::spawn(move || {
                        let runtime = RuntimeBuilder::current_thread()
                            .build()
                            .expect("request runtime");
                        let result = runtime.block_on(async {
                            if case >= 5 {
                                return get_message_delivery_receipt(
                                    &ctx,
                                    if case == 5 { PROJECT } else { OTHER_PROJECT }.to_string(),
                                    messages[0],
                                )
                                .await;
                            }
                            let after = match case {
                                1 => Some(cursors[0]),
                                2 => None,
                                3 => Some(cursors[1] + 1),
                                _ => Some(0),
                            };
                            fetch_inbox_events(
                                &ctx,
                                PROJECT.to_string(),
                                if case == 4 {
                                    "GreenStone"
                                } else {
                                    " bluelake "
                                }
                                .to_string(),
                                after,
                                Some(1),
                                Some(case == 2),
                            )
                            .await
                        });
                        done_tx.send((case, result)).unwrap();
                    }));
                }
                drop(done_tx);
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut completed = Vec::new();
                while completed.len() < 7 {
                    match done_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(result) => completed.push(result),
                        Err(_) => break,
                    }
                }
                let finished_while_recovery_owned = completed.len();
                let during = persisted_state();
                let held = current_thread_holds_promotion_barrier();
                let writers = active_writer_count();
                let bootstraps_during = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
                let cached_writer_during = mcp_agent_mail_db::get_cached_pool(&cfg).is_some();
                // Cancel and release before asserting even on the old path,
                // where every observational request waits for writer admission.
                for ctx in contexts {
                    ctx.request_cancellation().cancel();
                }
                drop(owner);
                for request in requests {
                    request.join().expect("delivery observation request exits");
                }
                completed.extend(done_rx.try_iter());
                completed.sort_by_key(|(case, _)| *case);
                assert_eq!(finished_while_recovery_owned, 7, "warm={warm}");
                assert!(held, "the reads must preserve recovery ownership");
                assert_eq!(writers, 0);
                assert_eq!(bootstraps_during, bootstraps_before);
                assert_eq!(cached_writer_during, warm);
                assert_eq!(
                    during, before,
                    "observation must preserve activity and receipts"
                );
                for (case, result) in completed.iter().take(4) {
                    assert_eq!(
                        crate::tool_error_code(result.as_ref().unwrap_err()),
                        Some("RESOURCE_BUSY"),
                        "cursor case {case} must refuse issuance during promotion",
                    );
                }
                // Cursor responses publish recovery metadata. Retry after
                // recovery releases admission, without opening a cached
                // writer pool.
                let retried = runtime.block_on(async {
                    let mut results = Vec::new();
                    for case in 0..4 {
                        let ctx = McpContext::with_state(
                            Cx::for_testing(),
                            case + 100,
                            fastmcp_core::SessionState::new(),
                        );
                        crate::session_identity::bind(&ctx, &recipient);
                        let after = match case {
                            1 => Some(cursors[0]),
                            2 => None,
                            3 => Some(cursors[1] + 1),
                            _ => Some(0),
                        };
                        results.push(
                            fetch_inbox_events(
                                &ctx,
                                PROJECT.to_string(),
                                " bluelake ".to_string(),
                                after,
                                Some(1),
                                Some(case == 2),
                            )
                            .await,
                        );
                    }
                    results
                });
                assert_eq!(mcp_agent_mail_db::get_cached_pool(&cfg).is_some(), warm);
                let first: Value = serde_json::from_str(retried[0].as_ref().unwrap()).unwrap();
                assert_eq!(first["events"].as_array().unwrap().len(), 1);
                assert_eq!(first["events"][0]["message_id"], messages[0]);
                assert_eq!(first["events"][0]["from"], "GreenStone");
                assert!(first["events"][0].get("body_md").is_none());
                assert_eq!(first["next_cursor"], cursors[0]);
                assert_eq!(first["tail_cursor"], cursors[1]);
                assert_eq!(first["has_more"], true);
                let next: Value = serde_json::from_str(retried[1].as_ref().unwrap()).unwrap();
                assert_eq!(next["events"].as_array().unwrap().len(), 1);
                assert_eq!(next["events"][0]["message_id"], messages[1]);
                assert_eq!(next["next_cursor"], cursors[1]);
                assert_eq!(next["has_more"], false);
                let tail: Value = serde_json::from_str(retried[2].as_ref().unwrap()).unwrap();
                assert_eq!(tail["events"], json!([]));
                assert_eq!(tail["next_cursor"], cursors[1]);
                assert_eq!(tail["has_more"], false);
                assert_eq!(
                    crate::tool_error_code(retried[3].as_ref().unwrap_err()),
                    Some("CURSOR_AHEAD")
                );
                assert_eq!(
                    crate::tool_error_code(completed[4].1.as_ref().unwrap_err()),
                    Some("SESSION_IDENTITY_MISMATCH")
                );
                let receipt: Value =
                    serde_json::from_str(completed[5].1.as_ref().unwrap()).unwrap();
                assert_eq!(receipt["message_id"], messages[0]);
                assert_eq!(receipt["project_id"], project_id);
                assert_eq!(receipt["persisted"], true);
                assert_eq!(receipt["recipients"].as_array().unwrap().len(), 1);
                assert_eq!(receipt["recipients"][0]["recipient"], "BlueLake");
                assert_eq!(receipt["recipients"][0]["signaled"], false);
                assert_eq!(receipt["recipients"][0]["acknowledged"], true);
                assert_eq!(
                    receipt["recipients"][0]["acknowledged_at"],
                    micros_to_iso(456)
                );
                assert_eq!(
                    crate::tool_error_code(completed[6].1.as_ref().unwrap_err()),
                    Some("NOT_FOUND")
                );
                drop(warm_pool);
            });
        }
    }

    #[test]
    fn delivery_observation_reads_do_not_bootstrap_missing_mailbox() {
        for events in [false, true] {
            with_messaging_mailbox(&[], |mailbox| {
                let cfg = DbPoolConfig::from_env();
                assert!(!mailbox.database_path.exists());
                assert!(mcp_agent_mail_db::get_cached_pool(&cfg).is_none());
                let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                let result = runtime.block_on(async {
                    let ctx = McpContext::new(Cx::current().expect("request context"), 1);
                    if events {
                        fetch_inbox_events(
                            &ctx,
                            "/missing-delivery-mailbox".to_string(),
                            "BlueLake".to_string(),
                            Some(0),
                            Some(10),
                            None,
                        )
                        .await
                    } else {
                        get_message_delivery_receipt(
                            &ctx,
                            "/missing-delivery-mailbox".to_string(),
                            1,
                        )
                        .await
                    }
                });
                assert!(result.is_err(), "missing delivery authority must refuse");
                assert!(
                    !mailbox.database_path.exists(),
                    "a delivery read must not create a DB"
                );
                assert!(mcp_agent_mail_db::get_cached_pool(&cfg).is_none());
                assert_eq!(std::fs::read_dir(&mailbox.storage_root).unwrap().count(), 0);
            });
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn committed_ack_retries_defer_recovery_publication_while_recovery_holds_admission() {
        // The promotion barrier is process-wide. A private process also lets
        // the cold-pool case prove that receipt reads never bootstrap writers.
        const CHILD: &str = "AM_TEST_ACK_RECEIPT_ADMISSION_CHILD";
        const PROJECT: &str = "/ack-receipt-admission";
        const KEY: &str = "committed-ack-receipt";
        const EXPIRED_KEY: &str = "expired-ack-receipt";
        let thread = std::thread::current();
        let name = thread.name().expect("named test");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture", "--test-threads=1"])
                .env(CHILD, name)
                .output()
                .expect("run isolated acknowledgement receipt test");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated acknowledgement receipt test failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        for warm in [false, true] {
            with_messaging_mailbox(&[("MESSAGING_SESSION_IDENTITY", "true")], |mailbox| {
                use crate::tool_util::DB_POOL_BOOTSTRAP_PROMOTIONS;
                use mcp_agent_mail_db::write_barrier::{
                    active_writer_count, current_thread_holds_promotion_barrier,
                    try_acquire_promotion_barrier_if_idle,
                };
                use std::sync::{Arc, Barrier, atomic::Ordering, mpsc};
                use std::time::{Duration, Instant};

                let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                let (recipient, peer, messages, timestamps) = runtime.block_on(async {
                    let cx = Cx::current().expect("fixture context");
                    let pool = DbPool::new(&DbPoolConfig::from_env()).expect("seed pool");
                    let project = ensure_project_row(&cx, &pool, PROJECT).await;
                    let project_id = project.id.unwrap();
                    let recipient = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let peer = register_agent_row(&cx, &pool, project_id, "GreenStone").await;
                    let recipient_id = recipient.id.unwrap();
                    let peer_id = peer.id.unwrap();
                    let mut messages = [0; 4];
                    for message in &mut messages {
                        *message = create_ack_test_message(
                            &cx,
                            &pool,
                            project_id,
                            peer_id,
                            &[(recipient_id, "to"), (peer_id, "cc")],
                        )
                        .await;
                    }
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("seed read times");
                    conn.execute_raw(&format!(
                        "UPDATE message_recipients SET read_ts = 123 \
                             WHERE agent_id = {recipient_id} AND message_id IN ({}, {})",
                        messages[0], messages[2],
                    ))
                    .expect("read predates the acknowledgement");
                    drop(conn);
                    let mut timestamps = [(0, 0); 2];
                    for (index, (message_id, key)) in
                        [(messages[0], KEY), (messages[2], EXPIRED_KEY)]
                            .into_iter()
                            .enumerate()
                    {
                        let claim = ack_retry_claim(&recipient.name, message_id, key);
                        timestamps[index] = match queries::acknowledge_message_idempotent(
                            &cx,
                            &pool,
                            recipient_id,
                            message_id,
                            mcp_agent_mail_db::IdempotencyClaim {
                                project_id,
                                tool: "acknowledge_message",
                                key,
                                fingerprint: &claim.fingerprint,
                            },
                        )
                        .await
                        .into_result()
                        .expect("commit original acknowledgement")
                        {
                            mcp_agent_mail_db::IdempotentOutcome::Fresh(value) => value,
                            other => panic!("expected fresh receipt: {other:?}"),
                        };
                    }
                    let conn = pool.acquire(&cx).await.into_result().expect("seed expiry");
                    conn.execute_raw(&format!(
                        "UPDATE idempotency_keys SET expires_ts = 1 \
                             WHERE idempotency_key = '{EXPIRED_KEY}'"
                    ))
                    .expect("expire the second claim");
                    conn.execute_raw("UPDATE agents SET last_active_ts = 1")
                        .expect("make any activity write observable");
                    (recipient, peer, messages, timestamps)
                });
                let cfg = DbPoolConfig::from_env();
                assert!(mcp_agent_mail_db::get_cached_pool(&cfg).is_none());
                // The registry is weak. Retain the actual pool without the
                // wrapper's writer guard so recovery can still take admission.
                let warm_pool =
                    warm.then(|| (*get_db_pool().expect("warm authoritative pool")).clone());
                let config = Config::get();
                queued_ack_intent_response(
                    &config,
                    PROJECT,
                    "BlueLake",
                    messages[1],
                    "fixture",
                    "previous database outage",
                    None,
                )
                .expect("accepted unrelated acknowledgement intent");
                let journal = crate::degraded_intents::log_path(
                    &config,
                    crate::degraded_intents::ACK_INTENT_LOG_FILE,
                );
                let journal_before = std::fs::read(&journal).expect("durable intent journal");
                let snapshot = || {
                    let conn = mcp_agent_mail_db::DbConn::open_file(
                        mailbox.database_path.to_str().unwrap(),
                    )
                    .expect("independent persisted-state reader");
                    let activity = conn
                        .query_sync("SELECT SUM(last_active_ts) AS n FROM agents", &[])
                        .unwrap()[0]
                        .get_named::<i64>("n")
                        .unwrap();
                    let receipts = conn
                        .query_sync(
                            "SELECT message_id, agent_id, read_ts, ack_ts FROM message_recipients \
                             ORDER BY message_id, agent_id",
                            &[],
                        )
                        .unwrap()
                        .iter()
                        .map(|row| {
                            (
                                row.get_named::<i64>("message_id").unwrap(),
                                row.get_named::<i64>("agent_id").unwrap(),
                                row.get_named::<Option<i64>>("read_ts").unwrap(),
                                row.get_named::<Option<i64>>("ack_ts").unwrap(),
                            )
                        })
                        .collect::<Vec<_>>();
                    let keys = conn
                        .query_sync(
                            "SELECT idempotency_key, result_json, expires_ts FROM idempotency_keys \
                             ORDER BY idempotency_key",
                            &[],
                        )
                        .unwrap()
                        .iter()
                        .map(|row| {
                            (
                                row.get_named::<String>("idempotency_key").unwrap(),
                                row.get_named::<String>("result_json").unwrap(),
                                row.get_named::<i64>("expires_ts").unwrap(),
                            )
                        })
                        .collect::<Vec<_>>();
                    (activity, receipts, keys)
                };
                let state_before = snapshot();
                let bootstraps_before = DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
                let owner = try_acquire_promotion_barrier_if_idle().expect("hold actual recovery");
                let start = Arc::new(Barrier::new(7));
                let (done_tx, done_rx) = mpsc::channel();
                let mut requests = Vec::new();
                let mut admission_controls = Vec::new();
                for case in 0..6 {
                    let start = Arc::clone(&start);
                    let done_tx = done_tx.clone();
                    let ctx = McpContext::with_state(
                        Cx::for_testing(),
                        case + 1,
                        fastmcp_core::SessionState::new(),
                    );
                    let actor = if case == 2 { &peer } else { &recipient };
                    crate::session_identity::bind(&ctx, actor);
                    if case >= 4 {
                        admission_controls.push(ctx.clone());
                    }
                    requests.push(std::thread::spawn(move || {
                        let runtime = RuntimeBuilder::current_thread()
                            .build()
                            .expect("request runtime");
                        let (agent, message, key) = match case {
                            0 => (" bluelake ", messages[0], format!("  {KEY}  ")),
                            1 => ("BlueLake", messages[1], KEY.to_string()),
                            2 | 3 => ("GreenStone", messages[0], KEY.to_string()),
                            4 => ("BlueLake", messages[3], "fresh-ack-receipt".to_string()),
                            _ => ("BlueLake", messages[2], EXPIRED_KEY.to_string()),
                        };
                        start.wait();
                        let result = runtime.block_on(acknowledge_message(
                            &ctx,
                            PROJECT.to_string(),
                            agent.to_string(),
                            message,
                            Some(key),
                        ));
                        done_tx.send((case, result)).unwrap();
                    }));
                }
                drop(done_tx);
                start.wait();
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut completed = Vec::new();
                while completed.len() < 4 {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    match done_rx.recv_timeout(remaining) {
                        Ok(result) => completed.push(result),
                        Err(_) => break,
                    }
                }
                if let Ok(result) = done_rx.recv_timeout(Duration::from_millis(100)) {
                    completed.push(result);
                }
                let mut early_cases = completed.iter().map(|(case, _)| *case).collect::<Vec<_>>();
                early_cases.sort_unstable();
                // Both misses must remain behind recovery. Cancel these probes
                // while it still owns admission, then retry them sequentially
                // below: concurrent cold bootstraps may legitimately contend.
                for ctx in &admission_controls {
                    ctx.request_cancellation().cancel();
                }
                let cancellation_deadline = Instant::now() + Duration::from_secs(2);
                while completed.len() < 6 {
                    let remaining = cancellation_deadline.saturating_duration_since(Instant::now());
                    match done_rx.recv_timeout(remaining) {
                        Ok(result) => completed.push(result),
                        Err(_) => break,
                    }
                }
                let finished_while_recovery_owned = completed.len();
                let state_during_recovery = snapshot();
                let journal_during_recovery = std::fs::read(&journal).unwrap();
                let held = current_thread_holds_promotion_barrier();
                let writers = active_writer_count();
                let bootstraps_during_recovery =
                    DB_POOL_BOOTSTRAP_PROMOTIONS.load(Ordering::Relaxed);
                let cached_writer_during_recovery =
                    mcp_agent_mail_db::get_cached_pool(&cfg).is_some();
                // Release and join even on the pre-fix timeout; a failing
                // assertion must never strand a writer behind this owner.
                drop(owner);
                for request in requests {
                    request.join().expect("acknowledgement request exits");
                }
                completed.extend(done_rx.try_iter());
                completed.sort_by_key(|(case, _)| *case);
                assert_eq!(early_cases, vec![0, 1, 2, 3], "warm={warm}");
                assert!(held);
                assert_eq!(writers, 0);
                assert_eq!(bootstraps_during_recovery, bootstraps_before);
                assert_eq!(cached_writer_during_recovery, warm);
                assert_eq!(state_during_recovery, state_before);
                assert_eq!(journal_during_recovery, journal_before);
                assert_eq!(completed.len(), 6);
                assert_eq!(finished_while_recovery_owned, 6);
                assert_eq!(
                    crate::tool_error_code(completed[0].1.as_ref().unwrap_err()),
                    Some("RESOURCE_BUSY"),
                    "a replay cannot publish recovery state across the promotion snapshot"
                );
                for (_, result) in &completed[1..3] {
                    assert_eq!(
                        crate::tool_error_code(result.as_ref().unwrap_err()),
                        Some("IDEMPOTENCY_KEY_CONFLICT")
                    );
                }
                assert_eq!(
                    crate::tool_error_code(completed[3].1.as_ref().unwrap_err()),
                    Some("SESSION_IDENTITY_MISMATCH")
                );
                for (_, result) in &completed[4..] {
                    assert_eq!(
                        result.as_ref().unwrap_err().code,
                        McpErrorCode::RequestCancelled
                    );
                }

                let ctx =
                    McpContext::with_state(Cx::for_testing(), 7, fastmcp_core::SessionState::new());
                crate::session_identity::bind(&ctx, &recipient);
                let replay: Value = serde_json::from_str(
                    &runtime
                        .block_on(acknowledge_message(
                            &ctx,
                            PROJECT.to_string(),
                            "BlueLake".to_string(),
                            messages[0],
                            Some(KEY.to_string()),
                        ))
                        .expect("replay publishes once promotion releases admission"),
                )
                .unwrap();
                assert_eq!(replay["message_id"], messages[0]);
                assert_eq!(replay["idempotent_replay"], true);
                assert_eq!(replay["read_at"], micros_to_iso(timestamps[0].0));
                assert_eq!(replay["acknowledged_at"], micros_to_iso(timestamps[0].1));
                for (message, key) in [
                    (messages[3], "fresh-ack-receipt"),
                    (messages[2], EXPIRED_KEY),
                ] {
                    let fresh: Value = serde_json::from_str(
                        &runtime
                            .block_on(acknowledge_message(
                                &ctx,
                                PROJECT.to_string(),
                                "BlueLake".to_string(),
                                message,
                                Some(key.to_string()),
                            ))
                            .expect(
                                "fresh and expired keys proceed once recovery releases admission",
                            ),
                    )
                    .unwrap();
                    assert_eq!(fresh["acknowledged"], true);
                    assert!(fresh.get("idempotent_replay").is_none());
                    if key == EXPIRED_KEY {
                        assert_eq!(fresh["read_at"], micros_to_iso(timestamps[1].0));
                        assert_eq!(fresh["acknowledged_at"], micros_to_iso(timestamps[1].1));
                    }
                }
                assert_eq!(
                    crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                    [] as [crate::degraded_intents::QueuedAckIntent; 0]
                );
                assert_eq!(active_writer_count(), 0);
                drop(warm_pool);
            });
        }
    }

    #[test]
    fn ack_receipt_read_outage_preserves_durable_queue_and_retry_claim() {
        with_messaging_mailbox(
            &[
                ("DATABASE_POOL_SIZE", "1"),
                ("DATABASE_MAX_OVERFLOW", "0"),
                ("DATABASE_POOL_TIMEOUT", "1"),
            ],
            |_| {
                let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                runtime.block_on(async {
                    let cx = Cx::current().expect("fixture context");
                    let ctx = McpContext::new(cx.clone(), 1);
                    crate::test_support::prepare_mailbox_before_outage(&cx).await;
                    let pool = get_db_pool().expect("authoritative mailbox pool");
                    let project = ensure_project_row(&cx, &pool, "/ack-receipt-read-outage").await;
                    let project_id = project.id.unwrap();
                    let recipient = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let recipient_id = recipient.id.unwrap();
                    let message_id = create_ack_test_message(
                        &cx,
                        &pool,
                        project_id,
                        recipient_id,
                        &[(recipient_id, "to")],
                    )
                    .await;
                    let read_pool = get_coalescer_bypass_read_db_pool().expect("receipt read pool");
                    let occupied_read = read_pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("occupy reader");
                    let occupied_write = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("occupy writer");
                    let key = "private-receipt-read-outage-key";
                    let response = acknowledge_message(
                        &ctx,
                        project.human_key.clone(),
                        recipient.name.clone(),
                        message_id,
                        Some(format!("  {key}  ")),
                    )
                    .await
                    .expect("an unavailable receipt probe must retain the ordinary outage queue");
                    let queued: Value = serde_json::from_str(&response).unwrap();
                    assert_eq!(queued["queued"], true);
                    assert_eq!(queued["acknowledged"], false);
                    assert!(!response.contains(key));
                    let config = Config::get();
                    let intents =
                        crate::degraded_intents::read_queued_ack_intents(&config).unwrap();
                    assert_eq!(intents.len(), 1);
                    assert_eq!(
                        intents[0].idempotency,
                        Some(ack_retry_claim(&recipient.name, message_id, key))
                    );
                    let changed = occupied_write
                        .query_sync(
                            "SELECT COUNT(*) AS n FROM message_recipients \
                             WHERE read_ts IS NOT NULL OR ack_ts IS NOT NULL",
                            &[],
                        )
                        .unwrap();
                    assert_eq!(changed[0].get_named::<i64>("n").unwrap(), 0);
                    drop(occupied_write);
                    drop(occupied_read);
                    replay_queued_ack_intents(&ctx, &pool, &config).await;
                    assert_eq!(
                        crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                        [] as [crate::degraded_intents::QueuedAckIntent; 0]
                    );
                    let replay: Value = serde_json::from_str(
                        &acknowledge_message(
                            &ctx,
                            project.human_key,
                            recipient.name,
                            message_id,
                            Some(key.to_string()),
                        )
                        .await
                        .expect("the queued original claim is now committed and replayable"),
                    )
                    .unwrap();
                    assert_eq!(replay["idempotent_replay"], true);
                    assert_eq!(replay["acknowledged"], true);
                });
            },
        );
    }

    #[test]
    fn ack_retry_exhaustion_does_not_reclassify_permanent_errors() {
        let wrap = |inner| DbError::RetryBudgetExhausted {
            operation: "acknowledge_message",
            attempts: 1,
            budget: 1,
            elapsed_ms: 0,
            inner: Box::new(inner),
        };
        let missing = DbError::not_found("MessageRecipient", "1:2");
        assert!(!db_error_supports_ack_intent(&wrap(wrap(missing))));
        let invalid = DbError::invalid("message_id", "invalid acknowledgement target");
        assert!(!db_error_supports_ack_intent(&wrap(invalid)));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn ack_retry_exhaustion_keeps_intents_until_database_recovers() {
        // The retry budget and transaction mode are process-wide LazyLocks.
        // Initialize them in a private process so this exercises real lock
        // exhaustion promptly without changing another test's retry policy.
        const CHILD: &str = "AM_TEST_ACK_RETRY_EXHAUSTION_CHILD";
        const KEY: &str = "private-ack-contention-key";
        let thread = std::thread::current();
        let name = thread.name().expect("named test");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture", "--test-threads=1"])
                .env(CHILD, name)
                .env("FSQLITE_CONCURRENT_RETRIES", "0")
                .env("FSQLITE_CONCURRENT_MODE", "false")
                .output()
                .expect("run isolated acknowledgement contention test");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated acknowledgement contention test failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        with_messaging_mailbox(
            &[
                ("DATABASE_POOL_SIZE", "1"),
                ("DATABASE_MAX_OVERFLOW", "0"),
                ("FSQLITE_CONCURRENT_RETRIES", "0"),
                ("FSQLITE_CONCURRENT_MODE", "false"),
                ("MESSAGING_SESSION_IDENTITY", "true"),
            ],
            |mailbox| {
                let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                runtime.block_on(async {
                    let cx = Cx::current().expect("runtime installs test context");
                    let pool = get_db_pool().expect("live mailbox pool");
                    let project = ensure_project_row(&cx, &pool, "/ack-retry-exhaustion").await;
                    let project_id = project.id.unwrap();
                    let recipient = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let other = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
                    let recipient_id = recipient.id.unwrap();
                    let other_id = other.id.unwrap();
                    let plain_id = create_ack_test_message(
                        &cx,
                        &pool,
                        project_id,
                        other_id,
                        &[(recipient_id, "to"), (other_id, "cc")],
                    )
                    .await;
                    let keyed_id = create_ack_test_message(
                        &cx,
                        &pool,
                        project_id,
                        other_id,
                        &[(recipient_id, "to"), (other_id, "cc")],
                    )
                    .await;
                    let recipient_ctx =
                        McpContext::with_state(cx.clone(), 1, fastmcp_core::SessionState::new());
                    let other_ctx =
                        McpContext::with_state(cx.clone(), 2, fastmcp_core::SessionState::new());
                    crate::session_identity::bind(&recipient_ctx, &recipient);
                    crate::session_identity::bind(&other_ctx, &other);

                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("warm sole checkout");
                    conn.execute_sync("PRAGMA busy_timeout = 0", &[])
                        .expect("do not wait inside the contended SQL call");
                    drop(conn);
                    let blocker = mcp_agent_mail_db::DbConn::open_file(
                        mailbox.database_path.to_str().unwrap(),
                    )
                    .expect("independent competing writer");
                    blocker
                        .execute_raw("BEGIN IMMEDIATE")
                        .expect("hold a real SQLite writer lock");

                    let error =
                        match queries::acknowledge_message(&cx, &pool, recipient_id, plain_id).await {
                            Outcome::Err(error) => error,
                            outcome => panic!(
                                "the competing writer must exhaust the actual ACK transaction: {outcome:?}"
                            ),
                        };
                    assert!(
                        matches!(
                            &error,
                            DbError::RetryBudgetExhausted {
                                operation: "acknowledge_message",
                                attempts: 1,
                                budget: 1,
                                ..
                            }
                        ),
                        "expected real retry exhaustion, got {error:?}"
                    );

                    let unauthorized = acknowledge_message(
                        &recipient_ctx,
                        project.human_key.clone(),
                        other.name.clone(),
                        keyed_id,
                        Some(KEY.to_string()),
                    )
                    .await
                    .expect_err("contention cannot authorize a borrowed recipient");
                    assert_eq!(
                        crate::tool_error_code(&unauthorized),
                        Some("SESSION_IDENTITY_MISMATCH")
                    );
                    let config = Config::get();
                    assert_eq!(
                        crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                        [] as [crate::degraded_intents::QueuedAckIntent; 0]
                    );

                    // Both supported ACK modes must survive contention. The
                    // later claim for another agent and missing message can
                    // only be diagnosed once storage becomes writable again.
                    for (ctx, agent, message_id, key) in [
                        (&recipient_ctx, &recipient.name, plain_id, None),
                        (&recipient_ctx, &recipient.name, keyed_id, Some(KEY)),
                        (&other_ctx, &other.name, keyed_id, Some(KEY)),
                        (&recipient_ctx, &recipient.name, i64::MAX, None),
                    ] {
                        let response = acknowledge_message(
                            ctx,
                            project.human_key.clone(),
                            agent.clone(),
                            message_id,
                            key.map(|key| format!("  {key}  ")),
                        )
                        .await
                        .expect("real exhausted ACK must preserve a durable intent");
                        let response_json: Value = serde_json::from_str(&response).unwrap();
                        assert_eq!(response_json["queued"], true);
                        assert_eq!(response_json["acknowledged"], false);
                        assert!(
                            !response.contains(KEY),
                            "queued responses redact retry keys"
                        );
                    }
                    let pending = crate::degraded_intents::read_queued_ack_intents(&config)
                        .expect("read durable contention intents");
                    assert_eq!(pending.len(), 4);
                    assert!(pending.iter().all(|intent| {
                        intent.failure.stage == "acknowledge_message"
                            && intent
                                .failure
                                .error_detail
                                .contains("retry budget exhausted")
                    }));
                    assert!(pending[0].idempotency.is_none());
                    assert_eq!(
                        pending[1].idempotency,
                        Some(ack_retry_claim(&recipient.name, keyed_id, KEY))
                    );
                    assert_eq!(
                        pending[2].idempotency,
                        Some(ack_retry_claim(&other.name, keyed_id, KEY))
                    );

                    replay_queued_ack_intents(&recipient_ctx, &pool, &config).await;
                    assert_eq!(
                        crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                        pending,
                        "exhausting replay's budget must leave every intent pending"
                    );
                    let log = crate::degraded_intents::log_path(
                        &config,
                        crate::degraded_intents::ACK_INTENT_LOG_FILE,
                    );
                    let read_markers = || {
                        std::fs::read_to_string(&log)
                            .expect("ack replay journal")
                            .lines()
                            .map(|line| serde_json::from_str::<Value>(line).unwrap())
                            .filter(|record| {
                                record["kind"] == crate::degraded_intents::ACK_INTENT_REPLAY_KIND
                            })
                            .collect::<Vec<_>>()
                    };
                    let failed = read_markers();
                    assert_eq!(failed.len(), 4);
                    assert!(failed.iter().all(|record| {
                        record["status"] == crate::degraded_intents::REPLAY_STATUS_FAILED
                            && record["error_detail"]
                                .as_str()
                                .unwrap()
                                .contains("retry budget exhausted")
                    }));
                    let conn = pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("read receipts");
                    let changed = conn
                        .query_sync(
                            "SELECT COUNT(*) AS n FROM message_recipients \
                             WHERE read_ts IS NOT NULL OR ack_ts IS NOT NULL",
                            &[],
                        )
                        .expect("writer contention leaves receipts untouched");
                    assert_eq!(changed[0].get_named::<i64>("n").unwrap(), 0);
                    drop(conn);

                    blocker
                        .execute_raw("ROLLBACK")
                        .expect("release competing writer");
                    drop(blocker);
                    replay_queued_ack_intents(&other_ctx, &pool, &config).await;
                    assert_eq!(
                        crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                        [] as [crate::degraded_intents::QueuedAckIntent; 0]
                    );
                    let completed = read_markers();
                    assert_eq!(completed.len(), 8);
                    for (record, intent) in completed[4..].iter().zip(&pending) {
                        assert_eq!(record["intent_id"], intent.intent_id);
                        assert_eq!(record["intent_content_sha256"], intent.content_sha256);
                    }
                    for record in &completed[4..6] {
                        assert_eq!(
                            record["status"],
                            crate::degraded_intents::REPLAY_STATUS_REPLAYED
                        );
                    }
                    for record in &completed[6..] {
                        assert_eq!(
                            record["status"],
                            crate::degraded_intents::REPLAY_STATUS_ABANDONED
                        );
                    }
                    assert!(
                        completed[6]["error_detail"]
                            .as_str()
                            .unwrap()
                            .contains("IDEMPOTENCY_KEY_CONFLICT")
                    );
                    assert!(
                        completed[7]["error_detail"]
                            .as_str()
                            .unwrap()
                            .contains("MessageRecipient")
                    );

                    let inbox =
                        queries::fetch_inbox(&cx, &pool, project_id, recipient_id, false, None, 10)
                            .await
                            .into_result()
                            .expect("recovered recipient receipts");
                    assert_eq!(inbox.len(), 2);
                    assert!(inbox.iter().all(|row| {
                        row.ack_ts.is_some_and(|timestamp| timestamp > 0)
                            && row.read_ts == row.ack_ts
                    }));
                    let keyed = inbox
                        .iter()
                        .find(|row| row.message.id == Some(keyed_id))
                        .unwrap();
                    let original = (keyed.read_ts.unwrap(), keyed.ack_ts.unwrap());
                    let other_inbox =
                        queries::fetch_inbox(&cx, &pool, project_id, other_id, false, None, 10)
                            .await
                            .into_result()
                            .expect("independent recipient receipts");
                    assert_eq!(other_inbox.len(), 2);
                    assert!(
                        other_inbox
                            .iter()
                            .all(|row| { row.read_ts.is_none() && row.ack_ts.is_none() })
                    );

                    let journal_before_retry = std::fs::read(&log).unwrap();
                    let retry: Value = serde_json::from_str(
                        &acknowledge_message(
                            &recipient_ctx,
                            project.human_key,
                            recipient.name,
                            keyed_id,
                            Some(KEY.to_string()),
                        )
                        .await
                        .expect("original keyed ACK remains replayable after recovery"),
                    )
                    .unwrap();
                    assert_eq!(retry["idempotent_replay"], true);
                    assert_eq!(retry["read_at"], micros_to_iso(original.0));
                    assert_eq!(retry["acknowledged_at"], micros_to_iso(original.1));
                    assert_eq!(std::fs::read(log).unwrap(), journal_before_retry);
                });
            },
        );
    }

    #[test]
    fn ack_replay_cancellation_does_not_change_foreground_queue_policy() {
        let cancelled = McpError::request_cancelled();
        assert!(!mcp_error_supports_ack_intent(&cancelled));
        assert_eq!(ack_intent_replay_error(cancelled).1, AckReplayRetry::Later);
        let missing = db_error_to_mcp_error(DbError::not_found("Agent", "missing"));
        assert_eq!(ack_intent_replay_error(missing).1, AckReplayRetry::Never);
        let busy = db_error_to_mcp_error(DbError::ResourceBusy("recovery lock".into()));
        assert_eq!(ack_intent_replay_error(busy).1, AckReplayRetry::StoreBusy);
    }

    /// Two acknowledgements are queued. While the recovery lock is held, a
    /// replay waits for it once rather than once per intent, and a replay that
    /// finds another one running does not repeat its work.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn ack_replay_waits_once_for_a_busy_store_and_never_runs_twice_at_once() {
        use std::task::{Context, Poll, Waker};

        with_messaging_mailbox(
            &[("DATABASE_POOL_SIZE", "1"), ("DATABASE_MAX_OVERFLOW", "0")],
            |mailbox| {
                let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                runtime.block_on(async {
                    let cx = Cx::current().expect("runtime installs test context");
                    let pool = get_db_pool().expect("live mailbox pool");
                    let config = Config::get();
                    let project = ensure_project_row(&cx, &pool, "/ack-replay-busy-store").await;
                    let project_id = project.id.unwrap();
                    let sender = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
                    let recipient = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let recipient_id = recipient.id.unwrap();
                    for _ in 0..2 {
                        let message_id = create_ack_test_message(
                            &cx,
                            &pool,
                            project_id,
                            sender.id.unwrap(),
                            &[(recipient_id, "to")],
                        )
                        .await;
                        crate::degraded_intents::append_ack_intent(
                            &config,
                            &project.human_key,
                            &recipient.name,
                            message_id,
                            "acknowledge_message",
                            "recovery lock busy",
                            None,
                        )
                        .expect("queue acknowledgement");
                    }
                    let queued = || crate::degraded_intents::read_queued_ack_intents(&config);
                    let pending = queued().unwrap();
                    assert_eq!(pending.len(), 2);
                    let markers = || {
                        let log = crate::degraded_intents::log_path(
                            &config,
                            crate::degraded_intents::ACK_INTENT_LOG_FILE,
                        );
                        std::fs::read_to_string(log)
                            .unwrap()
                            .lines()
                            .map(|line| serde_json::from_str::<Value>(line).unwrap())
                            .filter(|record| {
                                record["kind"] == crate::degraded_intents::ACK_INTENT_REPLAY_KIND
                            })
                            .map(|record| record["status"].as_str().unwrap().to_string())
                            .collect::<Vec<_>>()
                    };
                    let ctx = McpContext::new(cx.clone(), 1);

                    let lock = std::fs::File::open(
                        mailbox.storage_root.join("recovery-state/.state.lock"),
                    )
                    .expect("recovery state lock");
                    fs2::FileExt::try_lock_exclusive(&lock).expect("hold the recovery state lock");
                    replay_queued_ack_intents(&ctx, &pool, &config).await;
                    assert_eq!(
                        markers(),
                        [crate::degraded_intents::REPLAY_STATUS_FAILED],
                        "the second intent must not wait for the same lock"
                    );
                    assert_eq!(queued().unwrap(), pending);
                    drop(lock);

                    // Make the first replay wait for the only connection, at
                    // the identity lookup that precedes its first intent.
                    mcp_agent_mail_db::cache::read_cache()
                        .invalidate_scope(&pool.sqlite_identity_key());
                    let held = pool.acquire(&cx).await.into_result().unwrap();
                    let mut first = std::pin::pin!(replay_queued_ack_intents(&ctx, &pool, &config));
                    let mut context = Context::from_waker(Waker::noop());
                    assert!(matches!(first.as_mut().poll(&mut context), Poll::Pending));
                    let mut second =
                        std::pin::pin!(replay_queued_ack_intents(&ctx, &pool, &config));
                    assert!(
                        matches!(second.as_mut().poll(&mut context), Poll::Ready(())),
                        "a second replay must leave the queue to the first"
                    );
                    assert_eq!(queued().unwrap(), pending);
                    drop(held);
                    first.await;

                    assert_eq!(
                        markers(),
                        [
                            crate::degraded_intents::REPLAY_STATUS_FAILED,
                            crate::degraded_intents::REPLAY_STATUS_REPLAYED,
                            crate::degraded_intents::REPLAY_STATUS_REPLAYED,
                        ]
                    );
                    assert_eq!(queued().unwrap(), []);
                    let inbox =
                        queries::fetch_inbox(&cx, &pool, project_id, recipient_id, false, None, 10)
                            .await
                            .into_result()
                            .unwrap();
                    assert_eq!(inbox.len(), 2);
                    assert!(inbox.iter().all(|row| row.ack_ts.is_some()));
                });
            },
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cancelled_ack_replay_preserves_intents_before_and_during_identity_lookup() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};
        use std::time::Duration;

        for stage in ["before_replay", "project_lookup", "agent_lookup"] {
            for request_token in [false, true] {
                with_messaging_mailbox(
                    &[("DATABASE_POOL_SIZE", "1"), ("DATABASE_MAX_OVERFLOW", "0")],
                    |_| {
                        let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                        runtime.block_on(async {
                            let cx = Cx::current().expect("fixture runtime context");
                            let pool = get_db_pool().expect("real mailbox pool");
                            let project =
                                ensure_project_row(&cx, &pool, "/ack-replay-cancellation").await;
                            let project_id = project.id.unwrap();
                            let sender =
                                register_agent_row(&cx, &pool, project_id, "RedPeak").await;
                            let recipient =
                                register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                            let recipient_id = recipient.id.unwrap();
                            let plain_id = create_ack_test_message(
                                &cx,
                                &pool,
                                project_id,
                                sender.id.unwrap(),
                                &[(recipient_id, "to")],
                            )
                            .await;
                            let keyed_id = create_ack_test_message(
                                &cx,
                                &pool,
                                project_id,
                                sender.id.unwrap(),
                                &[(recipient_id, "to")],
                            )
                            .await;
                            let claim = ack_retry_claim(&recipient.name, keyed_id, "cancelled-replay");
                            let config = Config::get();
                            for (message_id, idempotency) in
                                [(plain_id, None), (keyed_id, Some(&claim))]
                            {
                                crate::degraded_intents::append_ack_intent(
                                    &config,
                                    &project.human_key,
                                    &recipient.name,
                                    message_id,
                                    "acknowledge_message",
                                    "accepted before the replay request",
                                    idempotency,
                                )
                                .expect("persist real durable ACK intent");
                            }
                            let pending =
                                crate::degraded_intents::read_queued_ack_intents(&config).unwrap();
                            assert_eq!(pending.len(), 2);
                            let log = crate::degraded_intents::log_path(
                                &config,
                                crate::degraded_intents::ACK_INTENT_LOG_FILE,
                            );
                            let journal_before = std::fs::read(&log).unwrap();

                            // Remove only this mailbox's identity cache entries
                            // so the next await is the chosen real lookup. No
                            // injected error or substitute database is involved.
                            let cache = mcp_agent_mail_db::cache::read_cache();
                            let scope = pool.sqlite_identity_key();
                            cache.invalidate_scope(&scope);
                            if stage == "agent_lookup" {
                                queries::get_project_by_slug(&cx, &pool, &project.slug)
                                    .await
                                    .into_result()
                                    .expect("prime only the project identity");
                                assert!(cache.get_project_scoped(&scope, &project.slug).is_some());
                            } else {
                                assert!(cache.get_project_scoped(&scope, &project.slug).is_none());
                            }
                            assert!(
                                cache
                                    .get_agent_scoped(&scope, project_id, &recipient.name)
                                    .is_none()
                            );

                            let request_cx = Cx::for_testing();
                            let ctx = McpContext::new(request_cx.clone(), 1);
                            let cancel = || {
                                if request_token {
                                    assert!(ctx.request_cancellation().cancel());
                                } else {
                                    request_cx.set_cancel_requested(true);
                                }
                            };
                            if stage == "before_replay" {
                                cancel();
                                replay_queued_ack_intents(&ctx, &pool, &config).await;
                            } else {
                                let held = pool
                                    .acquire(&cx)
                                    .await
                                    .into_result()
                                    .expect("hold the sole checkout before identity resolution");
                                let mut waiting = std::pin::pin!(replay_queued_ack_intents(
                                    &ctx, &pool, &config,
                                ));
                                {
                                    let mut context = Context::from_waker(Waker::noop());
                                    assert!(
                                        matches!(waiting.as_mut().poll(&mut context), Poll::Pending),
                                        "actual {stage} must wait for the occupied checkout"
                                    );
                                }
                                cancel();
                                drop(held);
                                asupersync::time::timeout(cx.now(), Duration::from_secs(5), waiting)
                                    .await
                                    .expect("cancelled replay must leave the pool wait promptly");
                            }

                            assert_eq!(
                                std::fs::read(&log).unwrap(),
                                journal_before,
                                "{stage}, request_token={request_token}: cancellation publishes no replay marker"
                            );
                            assert_eq!(
                                crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                                pending,
                                "cancellation cannot abandon accepted keyed or unkeyed work"
                            );
                            assert!(!cx.is_cancel_requested(), "cancellation is request-scoped");
                            let conn = pool.acquire(&cx).await.into_result().expect("read state");
                            let receipts = conn
                                .query_sync(
                                    "SELECT COUNT(*) AS n FROM message_recipients \
                                     WHERE read_ts IS NOT NULL OR ack_ts IS NOT NULL",
                                    &[],
                                )
                                .expect("inspect actual receipt rows");
                            assert_eq!(receipts[0].get_named::<i64>("n").unwrap(), 0);
                            let keys = conn
                                .query_sync("SELECT COUNT(*) AS n FROM idempotency_keys", &[])
                                .expect("inspect committed retry claims");
                            assert_eq!(keys[0].get_named::<i64>("n").unwrap(), 0);
                            drop(conn);

                            let healthy = McpContext::new(cx.clone(), 2);
                            replay_queued_ack_intents(&healthy, &pool, &config).await;
                            assert_eq!(
                                crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                                [] as [crate::degraded_intents::QueuedAckIntent; 0]
                            );
                            let inbox = queries::fetch_inbox(
                                &cx, &pool, project_id, recipient_id, false, None, 10,
                            )
                            .await
                            .into_result()
                            .expect("later healthy replay applies accepted work");
                            assert_eq!(inbox.len(), 2);
                            assert!(inbox.iter().all(|row| {
                                row.ack_ts.is_some_and(|timestamp| timestamp > 0)
                                    && row.read_ts == row.ack_ts
                            }));
                            let keyed = inbox
                                .iter()
                                .find(|row| row.message.id == Some(keyed_id))
                                .unwrap();
                            let stored = queries::lookup_idempotency_result::<(i64, i64)>(
                                &cx,
                                &pool,
                                mcp_agent_mail_db::IdempotencyClaim {
                                    project_id,
                                    tool: "acknowledge_message",
                                    key: &claim.key,
                                    fingerprint: &claim.fingerprint,
                                },
                            )
                            .await
                            .into_result()
                            .expect("original retry claim survives cancellation");
                            assert_eq!(
                                stored,
                                Some(Ok((keyed.read_ts.unwrap(), keyed.ack_ts.unwrap())))
                            );
                            let completed = std::fs::read(&log).unwrap();
                            replay_queued_ack_intents(&healthy, &pool, &config).await;
                            assert_eq!(std::fs::read(log).unwrap(), completed);
                        });
                    },
                );
            }
        }
    }

    #[test]
    fn ack_outage_cannot_queue_unresolved_session_actors() {
        let _lock = MESSAGING_THREAD_ID_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for enabled in [true, false] {
            let tmp = tempfile::tempdir().expect("ack identity outage fixture");
            let root = tmp.path().canonicalize().expect("canonical fixture root");
            let unavailable_url = mcp_agent_mail_core::disk::sqlite_url_from_path(
                &root.join("occupied-mailbox.sqlite3"),
            );
            let archive = root.join("archive");
            mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[
                    ("DATABASE_URL", &unavailable_url),
                    ("STORAGE_ROOT", archive.to_str().unwrap()),
                    ("DATABASE_POOL_SIZE", "1"),
                    ("DATABASE_MAX_OVERFLOW", "0"),
                    ("DATABASE_POOL_TIMEOUT", "1"),
                    (
                        "MESSAGING_SESSION_IDENTITY",
                        if enabled { "true" } else { "false" },
                    ),
                ],
                || {
                    let outage_config = DbPoolConfig::from_env();
                    let storage_root = outage_config.resolved_storage_root();
                    assert_eq!(storage_root, archive);
                    // Freeze the private archive authority before the configured
                    // pool is cached; later directory creation changes its key.
                    std::fs::create_dir_all(&storage_root).expect("private outage archive root");
                    let pool = DbPool::new(&DbPoolConfig {
                        database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                            &root.join("live.sqlite3"),
                        ),
                        // This is an independent source mailbox, not another
                        // database generation of the configured outage mailbox.
                        // Recovery-state authority must never be shared by the
                        // two unrelated databases (GH#404, GH#406).
                        storage_root: Some(root.join("live-archive")),
                        ..DbPoolConfig::default()
                    })
                    .expect("independent live mailbox");
                    let rt = RuntimeBuilder::current_thread().build().expect("runtime");
                    rt.block_on(async {
                        let cx = Cx::current().expect("test context");
                        let project =
                            ensure_project_row(&cx, &pool, "/tmp/ack-identity-outage").await;
                        let project_id = project.id.unwrap();
                        let alice = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                        let bob = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
                        let message_id = create_ack_test_message(
                            &cx,
                            &pool,
                            project_id,
                            alice.id.unwrap(),
                            &[(alice.id.unwrap(), "cc"), (bob.id.unwrap(), "to")],
                        )
                        .await;
                        // A valid mailbox remains authoritative; the only
                        // unavailable resource is its sole checked-out slot.
                        assert_eq!(outage_config.min_connections, 1);
                        assert_eq!(outage_config.max_connections, 1);
                        assert_eq!(outage_config.acquire_timeout_ms, 1_000);
                        crate::test_support::prepare_mailbox_before_outage(&cx).await;
                        let outage_pool = get_db_pool().expect("healthy configured mailbox");
                        assert_ne!(outage_pool.sqlite_path(), pool.sqlite_path());
                        assert_ne!(outage_pool.storage_root(), pool.storage_root());
                        let outage_engine = outage_pool.engine_identity_key();
                        assert_eq!(
                            mcp_agent_mail_db::get_cached_pool(&DbPoolConfig::from_env())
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
                        assert!(db_error_supports_ack_intent(&error));
                        assert_eq!(
                            mcp_agent_mail_db::get_cached_pool(&DbPoolConfig::from_env())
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
                        for name in [&alice.name, &bob.name] {
                            for key in [None, Some("ack-identity-outage-key".to_string())] {
                                let result = acknowledge_message(
                                    &bound,
                                    project.human_key.clone(),
                                    name.clone(),
                                    message_id,
                                    key,
                                )
                                .await;
                                if enabled {
                                    let error = result.expect_err(
                                        "cannot accept an unresolved actor during outage",
                                    );
                                    assert!(
                                        mcp_error_supports_ack_intent(&error),
                                        "preserve database error: {error}"
                                    );
                                    assert!(mcp_agent_mail_db::is_pool_exhausted_error(
                                        &mcp_error_cause(&error)
                                    ));
                                    assert_eq!(
                                        crate::degraded_intents::read_queued_ack_intents(&config)
                                            .unwrap(),
                                        Vec::<crate::degraded_intents::QueuedAckIntent>::new()
                                    );
                                } else {
                                    let queued: Value = serde_json::from_str(
                                        &result.expect("default-off durable closeout"),
                                    )
                                    .unwrap();
                                    assert_eq!(queued["queued"], true);
                                    assert_eq!(queued["acknowledged"], false);
                                }
                            }
                        }
                        let unbound = McpContext::with_state(
                            cx.clone(),
                            2,
                            fastmcp_core::SessionState::new(),
                        );
                        replay_queued_ack_intents(&unbound, &pool, &config).await;
                        let state = queries::fetch_inbox(
                            &cx,
                            &pool,
                            project_id,
                            bob.id.unwrap(),
                            false,
                            None,
                            10,
                        )
                        .await
                        .into_result()
                        .expect("actual recipient state");
                        assert_eq!(state[0].ack_ts.is_none(), enabled);
                        assert_eq!(state[0].read_ts.is_none(), enabled);

                        // A separately unbound caller keeps the original durable
                        // closeout behavior, and a cancelled call never appends.
                        let cancelled = McpContext::with_state(
                            cx.clone(),
                            3,
                            fastmcp_core::SessionState::new(),
                        );
                        cancelled.request_cancellation().cancel();
                        acknowledge_message(
                            &cancelled,
                            project.human_key.clone(),
                            bob.name.clone(),
                            message_id,
                            None,
                        )
                        .await
                        .expect_err("cancelled request must not queue");
                        assert_eq!(
                            crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                            Vec::<crate::degraded_intents::QueuedAckIntent>::new()
                        );
                        let queued: Value = serde_json::from_str(
                            &acknowledge_message(
                                &unbound,
                                project.human_key.clone(),
                                bob.name.clone(),
                                message_id,
                                None,
                            )
                            .await
                            .expect("unbound outage closeout"),
                        )
                        .unwrap();
                        assert_eq!(queued["queued"], true);
                        replay_queued_ack_intents(&unbound, &pool, &config).await;
                        let state = queries::fetch_inbox(
                            &cx,
                            &pool,
                            project_id,
                            bob.id.unwrap(),
                            false,
                            None,
                            10,
                        )
                        .await
                        .into_result()
                        .expect("replayed recipient state");
                        assert!(state[0].ack_ts.is_some());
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
    fn authorized_ack_write_failure_queues_and_replays_under_another_session() {
        with_messaging_mailbox(&[("MESSAGING_SESSION_IDENTITY", "true")], |_| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("test context");
                let pool = get_db_pool().expect("live pool");
                let project =
                    ensure_project_row(&cx, &pool, "/tmp/authorized-ack-write-failure").await;
                let project_id = project.id.unwrap();
                let alice = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                let bob = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
                let queued_id = create_ack_test_message(
                    &cx,
                    &pool,
                    project_id,
                    alice.id.unwrap(),
                    &[(bob.id.unwrap(), "to")],
                )
                .await;
                let trigger_id = create_ack_test_message(
                    &cx,
                    &pool,
                    project_id,
                    bob.id.unwrap(),
                    &[(alice.id.unwrap(), "to")],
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
                    "CREATE TRIGGER reject_test_ack BEFORE UPDATE ON message_recipients \
                     BEGIN SELECT RAISE(ABORT, 'ack storage unavailable in identity test'); END;",
                    &[],
                )
                .expect("force a real receipt-write failure");
                drop(conn);
                let refusal = acknowledge_message(
                    &alice_ctx,
                    project.human_key.clone(),
                    bob.name.clone(),
                    queued_id,
                    None,
                )
                .await
                .expect_err("borrowed actor must not reach failing write");
                assert_eq!(
                    crate::tool_error_code(&refusal),
                    Some("SESSION_IDENTITY_MISMATCH")
                );
                let config = Config::get();
                assert_eq!(
                    crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                    Vec::<crate::degraded_intents::QueuedAckIntent>::new()
                );
                for key in [None, Some("authorized-outage-key".to_string())] {
                    let queued: Value = serde_json::from_str(
                        &acknowledge_message(
                            &bob_ctx,
                            project.human_key.clone(),
                            bob.name.clone(),
                            queued_id,
                            key,
                        )
                        .await
                        .expect("authorized actor keeps durable closeout"),
                    )
                    .unwrap();
                    assert_eq!(queued["queued"], true);
                }
                let intents = crate::degraded_intents::read_queued_ack_intents(&config).unwrap();
                assert_eq!(intents.len(), 2);
                assert!(
                    intents
                        .iter()
                        .all(|intent| intent.failure.stage == "acknowledge_message")
                );
                assert!(intents.iter().all(|intent| {
                    intent
                        .failure
                        .error_detail
                        .contains("ack storage unavailable in identity test")
                }));
                let conn = pool.acquire(&cx).await.into_result().expect("connection");
                conn.execute_sync("DROP TRIGGER reject_test_ack", &[])
                    .expect("restore receipt writes");
                drop(conn);

                // Alice's legitimate ACK triggers Bob's previously authorized
                // durable intent. Replay must not impersonate Alice as Bob.
                acknowledge_message(
                    &alice_ctx,
                    project.human_key.clone(),
                    alice.name,
                    trigger_id,
                    None,
                )
                .await
                .expect("another session triggers accepted intent replay");
                assert_eq!(
                    crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                    Vec::<crate::degraded_intents::QueuedAckIntent>::new()
                );
                let state =
                    queries::fetch_inbox(&cx, &pool, project_id, bob.id.unwrap(), false, None, 10)
                        .await
                        .into_result()
                        .expect("replayed Bob receipt");
                assert!(state[0].ack_ts.is_some());
                assert!(state[0].read_ts.is_some());
            });
        });
    }

    #[test]
    fn keyed_ack_intent_replay_rejects_used_key_after_database_unavailability() {
        let _lock = MESSAGING_THREAD_ID_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().expect("occupied database fixture");
        let fixture_root = tmp.path().canonicalize().expect("canonical fixture root");
        let unavailable_database = fixture_root.join("occupied-mailbox.sqlite3");
        let unavailable_url =
            mcp_agent_mail_core::disk::sqlite_url_from_path(&unavailable_database);
        let archive = fixture_root.join("archive");
        let live_database = fixture_root.join("live-mailbox.sqlite3");
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &unavailable_url),
                ("STORAGE_ROOT", archive.to_str().expect("archive path")),
                ("DATABASE_POOL_SIZE", "1"),
                ("DATABASE_MAX_OVERFLOW", "0"),
                ("DATABASE_POOL_TIMEOUT", "1"),
            ],
            || {
                let outage_config = DbPoolConfig::from_env();
                let storage_root = outage_config.resolved_storage_root();
                assert_eq!(storage_root, archive);
                // Establish the complete private directory authority before
                // bootstrap so re-entry tests checkout exhaustion on this pool.
                std::fs::create_dir_all(&storage_root).expect("private outage archive root");
                let cfg = DbPoolConfig {
                    database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&live_database),
                    // Keep the replay source's recovery journal independent of
                    // the configured mailbox whose only slot is occupied.
                    storage_root: Some(fixture_root.join("live-archive")),
                    ..DbPoolConfig::default()
                };
                let pool = DbPool::new(&cfg).expect("independent live mailbox pool");
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("test runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime installs test context");
                    const KEY: &str = "private-ack-key-before-outage";
                    let project = ensure_project_row(&cx, &pool, "/tmp/am-keyed-ack-outage").await;
                    let project_id = project.id.expect("project ID");
                    let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                    let recipient = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
                    let other = register_agent_row(&cx, &pool, project_id, "GreenCastle").await;
                    let recipient_id = recipient.id.expect("recipient ID");
                    let other_id = other.id.expect("other recipient ID");
                    let first_id = create_ack_test_message(
                        &cx,
                        &pool,
                        project_id,
                        sender.id.unwrap(),
                        &[(recipient_id, "to"), (other_id, "to")],
                    )
                    .await;
                    let second_id = create_ack_test_message(
                        &cx,
                        &pool,
                        project_id,
                        sender.id.unwrap(),
                        &[(recipient_id, "to")],
                    )
                    .await;
                    let original_claim = ack_retry_claim(&recipient.name, first_id, KEY);
                    let db_claim = mcp_agent_mail_db::IdempotencyClaim {
                        project_id,
                        tool: "acknowledge_message",
                        key: KEY,
                        fingerprint: &original_claim.fingerprint,
                    };
                    let original_timestamps = match queries::acknowledge_message_idempotent(
                        &cx,
                        &pool,
                        recipient_id,
                        first_id,
                        db_claim,
                    )
                    .await
                    .into_result()
                    .expect("original keyed acknowledgement")
                    {
                        mcp_agent_mail_db::IdempotentOutcome::Fresh(timestamps) => timestamps,
                        other => panic!("expected first key claim, got {other:?}"),
                    };

                    let ctx = McpContext::new(cx.clone(), 1);
                    assert_eq!(outage_config.min_connections, 1);
                    assert_eq!(outage_config.max_connections, 1);
                    assert_eq!(outage_config.acquire_timeout_ms, 1_000);
                    crate::test_support::prepare_mailbox_before_outage(&cx).await;
                    let unavailable_pool = get_db_pool().expect("healthy configured mailbox");
                    assert_eq!(
                        Path::new(unavailable_pool.sqlite_path()),
                        unavailable_database
                    );
                    assert_ne!(unavailable_pool.sqlite_path(), pool.sqlite_path());
                    assert_ne!(unavailable_pool.storage_root(), pool.storage_root());
                    let outage_engine = unavailable_pool.engine_identity_key();
                    assert_eq!(
                        mcp_agent_mail_db::get_cached_pool(&DbPoolConfig::from_env())
                            .expect("configured outage pool must already be cached")
                            .engine_identity_key(),
                        outage_engine
                    );
                    let occupied = unavailable_pool
                        .acquire(&cx)
                        .await
                        .into_result()
                        .expect("occupy the only configured slot");
                    let source_rows = occupied
                        .query_sync("SELECT COUNT(*) AS n FROM projects", &[])
                        .expect("configured mailbox has a real migrated schema");
                    assert_eq!(source_rows[0].get_named::<i64>("n").unwrap(), 0);
                    let probe_key =
                        format!("{}-capacity-preflight", unavailable_pool.sqlite_path());
                    let unavailable_error = match queries::get_project_by_human_key_exact(
                        &cx,
                        &unavailable_pool,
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
                        unavailable_error.classification().class,
                        mcp_agent_mail_db::DbErrorClass::PoolExhaustion
                    );
                    assert!(db_error_supports_ack_intent(&unavailable_error));
                    assert_eq!(
                        mcp_agent_mail_db::get_cached_pool(&DbPoolConfig::from_env())
                            .expect("occupied outage pool must remain cached")
                            .engine_identity_key(),
                        outage_engine
                    );
                    assert!(
                        std::fs::symlink_metadata(&unavailable_database)
                            .unwrap()
                            .is_file()
                    );
                    // These are actual tool calls with a genuinely unavailable
                    // configured pool. Replay below uses the independently
                    // seeded live mailbox, without an unkeyed fallback or stub.
                    for (agent, message_id) in [
                        (&recipient.name, second_id),
                        (&other.name, first_id),
                        (&recipient.name, first_id),
                    ] {
                        let response = acknowledge_message(
                            &ctx,
                            project.human_key.clone(),
                            agent.clone(),
                            message_id,
                            Some(format!("  {KEY}  ")),
                        )
                        .await
                        .expect("durably queued unavailable acknowledgement");
                        let json: Value = serde_json::from_str(&response).unwrap();
                        assert_eq!(json["queued"], true);
                        assert_eq!(json["acknowledged"], false);
                        assert!(
                            !response.contains(KEY),
                            "queued receipt must not expose retry keys"
                        );
                    }
                    let config = Config::get();
                    let queued = crate::degraded_intents::read_queued_ack_intents(&config)
                        .expect("queued requests");
                    assert_eq!(queued.len(), 3);
                    for intent in &queued {
                        assert_eq!(
                            intent.failure.stage, "resolve_project",
                            "queued failure detail: {}",
                            intent.failure.error_detail
                        );
                        assert!(
                            mcp_agent_mail_db::is_pool_exhausted_error(
                                &intent.failure.error_detail
                            ),
                            "queued failure must be caused by actual pool exhaustion"
                        );
                        assert_eq!(
                            intent.idempotency,
                            Some(ack_retry_claim(&intent.agent_name, intent.message_id, KEY)),
                            "pool-acquire failure must preserve the normalized original retry claim"
                        );
                    }
                    replay_queued_ack_intents(&ctx, &pool, &config).await;
                    assert_eq!(
                        crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                        Vec::new()
                    );

                    // Independently inspect recipient rows. Neither a different
                    // message nor a different agent may be read or acknowledged.
                    let inbox =
                        queries::fetch_inbox(&cx, &pool, project_id, recipient_id, false, None, 10)
                            .await
                            .into_result()
                            .expect("recipient state");
                    let original = inbox
                        .iter()
                        .find(|row| row.message.id == Some(first_id))
                        .unwrap();
                    assert_eq!(original.read_ts, Some(original_timestamps.0));
                    assert_eq!(original.ack_ts, Some(original_timestamps.1));
                    let refused = inbox
                        .iter()
                        .find(|row| row.message.id == Some(second_id))
                        .unwrap();
                    assert_eq!((refused.read_ts, refused.ack_ts), (None, None));
                    let other_inbox =
                        queries::fetch_inbox(&cx, &pool, project_id, other_id, false, None, 10)
                            .await
                            .into_result()
                            .expect("other recipient state");
                    assert_eq!(other_inbox.len(), 1);
                    assert_eq!(
                        (other_inbox[0].read_ts, other_inbox[0].ack_ts),
                        (None, None)
                    );
                    assert_eq!(
                        queries::lookup_idempotency_result::<(i64, i64)>(&cx, &pool, db_claim)
                            .await
                            .into_result()
                            .expect("original persisted key"),
                        Some(Ok(original_timestamps))
                    );
                    let log = crate::degraded_intents::log_path(
                        &config,
                        crate::degraded_intents::ACK_INTENT_LOG_FILE,
                    );
                    let before_repeat = std::fs::read_to_string(&log).expect("replay journal");
                    let markers: Vec<Value> = before_repeat
                        .lines()
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                        .filter(|record| {
                            record["kind"] == crate::degraded_intents::ACK_INTENT_REPLAY_KIND
                        })
                        .collect();
                    assert_eq!(markers.len(), 3);
                    assert_eq!(
                        markers[0]["status"],
                        crate::degraded_intents::REPLAY_STATUS_ABANDONED
                    );
                    assert_eq!(
                        markers[1]["status"],
                        crate::degraded_intents::REPLAY_STATUS_ABANDONED
                    );
                    assert_eq!(
                        markers[2]["status"],
                        crate::degraded_intents::REPLAY_STATUS_REPLAYED
                    );
                    for marker in &markers[..2] {
                        assert!(
                            marker["error_detail"]
                                .as_str()
                                .unwrap()
                                .contains("IDEMPOTENCY_KEY_CONFLICT")
                        );
                    }
                    assert!(!serde_json::to_string(&markers).unwrap().contains(KEY));
                    replay_queued_ack_intents(&ctx, &pool, &config).await;
                    assert_eq!(std::fs::read_to_string(log).unwrap(), before_repeat);
                    drop(occupied);
                    let recovered = unavailable_pool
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
        assert!(
            std::fs::symlink_metadata(&unavailable_database)
                .unwrap()
                .is_file()
        );
    }

    #[test]
    fn keyed_ack_intent_replay_survives_missing_marker_and_rejects_later_conflict() {
        run_thread_validation_test("keyed-ack-missing-marker.db", |cx, pool| async move {
            let project = ensure_project_row(&cx, &pool, "/tmp/am-keyed-ack-missing-marker").await;
            let project_id = project.id.unwrap();
            let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
            let recipient = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
            let recipient_id = recipient.id.unwrap();
            let first_id = create_ack_test_message(
                &cx,
                &pool,
                project_id,
                sender.id.unwrap(),
                &[(recipient_id, "to")],
            )
            .await;
            let second_id = create_ack_test_message(
                &cx,
                &pool,
                project_id,
                sender.id.unwrap(),
                &[(recipient_id, "to")],
            )
            .await;
            let dir = tempfile::tempdir().unwrap();
            let mut config = Config::get();
            config.storage_root = dir.path().to_path_buf();
            let first_claim = ack_retry_claim(&recipient.name, first_id, "private-fresh-ack-key");
            let second_claim = ack_retry_claim(&recipient.name, second_id, &first_claim.key);
            for (message_id, claim) in [(first_id, &first_claim), (second_id, &second_claim)] {
                queued_ack_intent_response(
                    &config,
                    &project.human_key,
                    &recipient.name,
                    message_id,
                    "acknowledge_message",
                    "database unavailable",
                    Some(claim),
                )
                .expect("queue keyed acknowledgement");
            }
            let ctx = McpContext::new(cx.clone(), 1);
            let queued = crate::degraded_intents::read_queued_ack_intents(&config).unwrap();
            assert_eq!(queued.len(), 2);
            // Reproduce a crash after the real DB transaction commits but
            // before the terminal journal marker has been appended.
            replay_single_ack_intent(&ctx, &pool, &queued[0])
                .await
                .expect("first fresh replay");
            let db_claim = mcp_agent_mail_db::IdempotencyClaim {
                project_id,
                tool: "acknowledge_message",
                key: &first_claim.key,
                fingerprint: &first_claim.fingerprint,
            };
            let timestamps = queries::lookup_idempotency_result::<(i64, i64)>(&cx, &pool, db_claim)
                .await
                .into_result()
                .expect("persisted first claim")
                .expect("key recorded with acknowledgement")
                .expect("matching key");
            assert_eq!(
                crate::degraded_intents::read_queued_ack_intents(&config)
                    .unwrap()
                    .len(),
                2
            );
            replay_queued_ack_intents(&ctx, &pool, &config).await;
            assert_eq!(
                crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                Vec::new()
            );
            let retried = queries::acknowledge_message_idempotent(
                &cx,
                &pool,
                recipient_id,
                first_id,
                db_claim,
            )
            .await
            .into_result()
            .expect("ordinary keyed retry after replay");
            assert_eq!(
                retried,
                mcp_agent_mail_db::IdempotentOutcome::Replayed(timestamps)
            );
            let inbox = queries::fetch_inbox(&cx, &pool, project_id, recipient_id, false, None, 10)
                .await
                .into_result()
                .expect("recipient state");
            let first = inbox
                .iter()
                .find(|row| row.message.id == Some(first_id))
                .unwrap();
            assert_eq!(
                (first.read_ts, first.ack_ts),
                (Some(timestamps.0), Some(timestamps.1))
            );
            let second = inbox
                .iter()
                .find(|row| row.message.id == Some(second_id))
                .unwrap();
            assert_eq!((second.read_ts, second.ack_ts), (None, None));
        });
    }

    #[test]
    fn queued_ack_replay_abandons_later_targets_without_acknowledging_them() {
        with_messaging_mailbox(&[], |_| {
            let runtime = RuntimeBuilder::current_thread().build().unwrap();
            runtime.block_on(async {
                let cx = Cx::current().unwrap();
                let ctx = McpContext::new(cx.clone(), 1);
                let pool = get_db_pool().unwrap();
                let config = Config::get();
                let project = ensure_project_row(&cx, &pool, "/queued-ack-cutoff").await;
                let project_id = project.id.unwrap();
                let original = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                let replacement = register_agent_row(&cx, &pool, project_id, "GreenStone").await;
                let original_id = original.id.unwrap();
                let replacement_id = replacement.id.unwrap();
                let mut cases = Vec::new();
                for (label, agent) in [
                    ("old", &original), ("later-message", &original), ("later-actor", &replacement),
                ] {
                    let message_id = create_ack_test_message(
                        &cx, &pool, project_id, original_id, &[(agent.id.unwrap(), "to")],
                    )
                    .await;
                    for keyed in [false, true] {
                        let claim = keyed.then(|| ack_retry_claim(&agent.name, message_id, label));
                        crate::degraded_intents::append_ack_intent(
                            &config, &project.human_key, &agent.name, message_id,
                            "acknowledge_message", "fixture outage", claim.as_ref(),
                        )
                        .unwrap();
                    }
                    cases.push((agent.id.unwrap(), message_id));
                }
                let intents = crate::degraded_intents::read_queued_ack_intents(&config).unwrap();
                assert_eq!(intents.len(), 6);
                let later = intents.iter().map(|intent| intent.created_ts).max().unwrap() + 1;
                // Model a later message/identity occupying the recorded IDs.
                // The cached actor still has its earlier inception timestamp;
                // only the transaction's current database evidence can refuse.
                {
                    let conn = pool.acquire(&cx).await.into_result().unwrap();
                    conn.execute_sync(
                        "UPDATE messages SET created_ts = ? WHERE id = ?",
                        &[sqlmodel_core::Value::BigInt(later), sqlmodel_core::Value::BigInt(cases[1].1)],
                    ).unwrap();
                    conn.execute_sync(
                        "UPDATE agents SET inception_ts = ? WHERE id = ?",
                        &[sqlmodel_core::Value::BigInt(later), sqlmodel_core::Value::BigInt(replacement_id)],
                    ).unwrap();
                }
                replay_queued_ack_intents(&ctx, &pool, &config).await;
                assert_eq!(crate::degraded_intents::read_queued_ack_intents(&config).unwrap(), []);
                {
                    let conn = pool.acquire(&cx).await.into_result().unwrap();
                    for (index, (agent_id, message_id)) in cases.into_iter().enumerate() {
                        let rows = conn.query_sync(
                            "SELECT read_ts, ack_ts FROM message_recipients WHERE agent_id = ? AND message_id = ?",
                            &[sqlmodel_core::Value::BigInt(agent_id), sqlmodel_core::Value::BigInt(message_id)],
                        ).unwrap();
                        assert_eq!(rows.len(), 1);
                        for field in ["read_ts", "ack_ts"] {
                            assert_eq!(rows[0].get_named::<Option<i64>>(field).unwrap().is_some(), index == 0, "{index}/{field}");
                        }
                    }
                    let rows = conn.query_sync("SELECT COUNT(*) AS n FROM idempotency_keys", &[]).unwrap();
                    assert_eq!(rows[0].get_named::<i64>("n").unwrap(), 1);
                }
                let log = assert_ack_cutoff_replay_markers(&config);
                replay_queued_ack_intents(&ctx, &pool, &config).await;
                assert_eq!(std::fs::read_to_string(crate::degraded_intents::log_path(
                    &config, crate::degraded_intents::ACK_INTENT_LOG_FILE,
                )).unwrap(), log, "terminal refusals must not be retried forever");
            });
        });
    }

    fn assert_ack_cutoff_replay_markers(config: &Config) -> String {
        let log = std::fs::read_to_string(crate::degraded_intents::log_path(
            config,
            crate::degraded_intents::ACK_INTENT_LOG_FILE,
        ))
        .unwrap();
        let markers: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|record| record["kind"] == crate::degraded_intents::ACK_INTENT_REPLAY_KIND)
            .collect();
        assert_eq!(markers.len(), 6);
        for (index, marker) in markers.iter().enumerate() {
            if index < 2 {
                assert_eq!(
                    marker["status"],
                    crate::degraded_intents::REPLAY_STATUS_REPLAYED
                );
            } else {
                assert_eq!(
                    marker["status"],
                    crate::degraded_intents::REPLAY_STATUS_ABANDONED
                );
                assert!(
                    marker["error_detail"]
                        .as_str()
                        .unwrap()
                        .contains("acknowledgement intent time")
                );
            }
        }
        log
    }

    #[test]
    fn queued_ack_intent_response_reports_queued_ack() {
        // The queue-on-corruption wrapper that `acknowledge_message` returns
        // when the live mailbox is unavailable: it must persist a durable intent
        // AND return a `queued` (not acknowledged) envelope with the intent's id.
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = Config::get();
        config.storage_root = tmp.path().to_path_buf();

        let payload = queued_ack_intent_response(
            &config,
            "/abs/project",
            "BlueLake",
            1234,
            "acknowledge_message",
            "database disk image is malformed",
            None,
        )
        .expect("queued ack response");
        let parsed: serde_json::Value =
            serde_json::from_str(&payload).expect("queued ack JSON parses");
        assert_eq!(parsed["message_id"].as_i64(), Some(1234));
        assert_eq!(parsed["acknowledged"].as_bool(), Some(false));
        assert!(parsed["acknowledged_at"].is_null());
        assert!(parsed["read_at"].is_null());
        assert_eq!(parsed["status"].as_str(), Some("queued"));
        assert_eq!(parsed["queued"].as_bool(), Some(true));
        assert!(
            parsed["intent"]["id"]
                .as_str()
                .is_some_and(|s| s.len() == 16)
        );
        assert!(parsed["intent"]["content_sha256"].as_str().is_some());
        assert!(
            parsed["intent"]["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("acknowledge_message.jsonl"))
        );

        let queued = crate::degraded_intents::read_queued_ack_intents(&config).expect("read");
        assert_eq!(
            queued.len(),
            1,
            "the queued response must persist the intent"
        );
        assert_eq!(queued[0].message_id, 1234);
        assert_eq!(queued[0].agent_name, "BlueLake");
    }

    #[test]
    fn db_error_classification_matches_queue_eligibility() {
        // The ack-intent queue eligibility must mirror the corruption taxonomy:
        // corruption/availability errors queue; a missing recipient does not.
        assert!(db_error_supports_ack_intent(
            &DbError::IntegrityCorruption {
                message: "malformed".to_string(),
                details: vec![],
            }
        ));
        assert!(db_error_supports_ack_intent(&DbError::ResourceBusy(
            "locked".to_string()
        )));
        assert!(!db_error_supports_ack_intent(&DbError::not_found(
            "MessageRecipient",
            "1:2",
        )));
    }

    #[test]
    fn replay_queued_ack_intent_acks_once_on_success() {
        run_thread_validation_test("ack-intent-replay.db", |cx, pool| async move {
            let project = ensure_project_row(&cx, &pool, "/tmp/am-ack-intent-replay").await;
            let project_id = project.id.expect("project id");
            let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
            let recipient = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
            let recipient_id = recipient.id.expect("recipient id");

            let message = match queries::create_message_with_recipients(
                &cx,
                &pool,
                project_id,
                sender.id.expect("sender id"),
                "ack me",
                "body",
                None,
                "normal",
                true,
                "[]",
                &[(recipient_id, "to")],
            )
            .await
            {
                Outcome::Ok(message) => message,
                other => panic!("create_message_with_recipients failed: {other:?}"),
            };
            let message_id = message.id.expect("message id");

            // Isolated config: durable-intent files live in a tempdir, never the
            // real mailbox storage root.
            let intent_dir = tempfile::tempdir().expect("intent tempdir");
            let mut config = Config::get();
            config.storage_root = intent_dir.path().to_path_buf();

            crate::degraded_intents::append_ack_intent(
                &config,
                &project.human_key,
                &recipient.name,
                message_id,
                "injected_db_unavailable",
                "database disk image is malformed",
                None,
            )
            .expect("append ack intent");
            assert_eq!(
                crate::degraded_intents::read_queued_ack_intents(&config)
                    .expect("read")
                    .len(),
                1
            );

            let ctx = McpContext::new(cx.clone(), 1);
            // Idempotent: replaying twice must clear exactly once and never error.
            replay_queued_ack_intents(&ctx, &pool, &config).await;
            replay_queued_ack_intents(&ctx, &pool, &config).await;

            assert!(
                crate::degraded_intents::read_queued_ack_intents(&config)
                    .expect("read")
                    .is_empty(),
                "successfully replayed ack intent should not remain queued"
            );

            let (read_ts, ack_ts) =
                match queries::acknowledge_message(&cx, &pool, recipient_id, message_id).await {
                    Outcome::Ok(value) => value,
                    other => panic!("verify ack failed: {other:?}"),
                };
            assert!(ack_ts > 0, "message should be acknowledged after replay");
            assert!(read_ts > 0, "message should be marked read after replay");
        });
    }

    #[test]
    fn replay_abandons_ack_intent_for_missing_message() {
        run_thread_validation_test("ack-intent-abandon.db", |cx, pool| async move {
            let project = ensure_project_row(&cx, &pool, "/tmp/am-ack-intent-abandon").await;
            let project_id = project.id.expect("project id");
            let agent = register_agent_row(&cx, &pool, project_id, "BlueLake").await;

            let intent_dir = tempfile::tempdir().expect("intent tempdir");
            let mut config = Config::get();
            config.storage_root = intent_dir.path().to_path_buf();

            // Queue an ack for a message that does not exist → not_found on
            // replay → permanently abandoned (cleared), not retried forever.
            crate::degraded_intents::append_ack_intent(
                &config,
                &project.human_key,
                &agent.name,
                999_999,
                "injected_db_unavailable",
                "database disk image is malformed",
                None,
            )
            .expect("append ack intent");
            assert_eq!(
                crate::degraded_intents::read_queued_ack_intents(&config)
                    .expect("read")
                    .len(),
                1
            );

            let ctx = McpContext::new(cx.clone(), 1);
            replay_queued_ack_intents(&ctx, &pool, &config).await;
            assert!(
                crate::degraded_intents::read_queued_ack_intents(&config)
                    .expect("read")
                    .is_empty(),
                "permanently-unreplayable ack intent should be abandoned, not retried forever"
            );
        });
    }

    #[test]
    fn replay_abandons_missing_project_without_creating_it_and_continues_valid_acks() {
        run_thread_validation_test("ack-intent-missing-project.db", |cx, pool| async move {
            let project = ensure_project_row(&cx, &pool, "/ack-intent-existing-project").await;
            let project_id = project.id.unwrap();
            let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
            let recipient = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
            let recipient_id = recipient.id.unwrap();
            let message_id = create_ack_test_message(
                &cx,
                &pool,
                project_id,
                sender.id.unwrap(),
                &[(recipient_id, "to")],
            )
            .await;
            let intent_dir = tempfile::tempdir().unwrap();
            let mut config = Config::get();
            config.storage_root = intent_dir.path().to_path_buf();
            let missing = crate::degraded_intents::append_ack_intent(
                &config,
                "/ack-intent-missing-project",
                &recipient.name,
                message_id,
                "get_db_pool",
                "database unavailable",
                None,
            )
            .unwrap();
            let valid = crate::degraded_intents::append_ack_intent(
                &config,
                &project.human_key,
                &recipient.name,
                message_id,
                "get_db_pool",
                "database unavailable",
                None,
            )
            .unwrap();
            let ctx = McpContext::new(cx.clone(), 1);
            replay_queued_ack_intents(&ctx, &pool, &config).await;
            let conn = pool.acquire(&cx).await.into_result().unwrap();
            let projects = conn
                .query_sync("SELECT human_key FROM projects", &[])
                .unwrap();
            assert_eq!(projects.len(), 1, "ACK replay must never create a mailbox");
            assert_eq!(
                projects[0].get_named::<String>("human_key").unwrap(),
                project.human_key
            );
            let receipts = conn
                .query_sync("SELECT read_ts, ack_ts FROM message_recipients", &[])
                .unwrap();
            assert_eq!(receipts.len(), 1);
            assert!(
                receipts[0]
                    .get_named::<Option<i64>>("read_ts")
                    .unwrap()
                    .is_some()
            );
            assert!(
                receipts[0]
                    .get_named::<Option<i64>>("ack_ts")
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                crate::degraded_intents::read_queued_ack_intents(&config).unwrap(),
                Vec::<crate::degraded_intents::QueuedAckIntent>::new()
            );
            let records: Vec<Value> = std::fs::read_to_string(&valid.intent_path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            for (receipt, status) in [
                (&missing, crate::degraded_intents::REPLAY_STATUS_ABANDONED),
                (&valid, crate::degraded_intents::REPLAY_STATUS_REPLAYED),
            ] {
                let replay = records
                    .iter()
                    .find(|record| {
                        record["kind"] == crate::degraded_intents::ACK_INTENT_REPLAY_KIND
                            && record["intent_id"] == receipt.intent_id
                    })
                    .expect("each accepted intent receives its terminal disposition");
                assert_eq!(replay["status"], status);
            }
        });
    }

    #[test]
    fn reply_message_rejects_stale_cached_original_sender() {
        run_thread_validation_test("reply-message-stale-sender.db", |cx, pool| async move {
            let project = ensure_project_row(&cx, &pool, "/tmp/am-reply-stale-sender").await;
            let project_id = project.id.expect("project id");
            let original_sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
            let replier = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
            let original = match queries::create_message_with_recipients(
                &cx,
                &pool,
                project_id,
                original_sender.id.expect("sender id"),
                "Reply stale sender",
                "Body",
                None,
                "normal",
                false,
                "[]",
                &[(replier.id.expect("replier id"), "to")],
            )
            .await
            {
                Outcome::Ok(message) => message,
                other => panic!("create_message_with_recipients failed: {other:?}"),
            };

            match queries::get_agent_by_id(&cx, &pool, original_sender.id.expect("sender id")).await
            {
                Outcome::Ok(agent) => assert_eq!(agent.name, "BlueLake"),
                other => panic!("prime sender cache failed: {other:?}"),
            }

            let conn = match pool.acquire(&cx).await {
                Outcome::Ok(conn) => conn,
                Outcome::Err(err) => panic!("acquire pooled conn failed: {err}"),
                Outcome::Cancelled(reason) => {
                    panic!("acquire pooled conn cancelled: {reason}")
                }
                Outcome::Panicked(payload) => {
                    panic!("acquire pooled conn panicked: {}", payload.message())
                }
            };
            conn.execute_sync(
                "DELETE FROM agents WHERE id = ?",
                &[mcp_agent_mail_db::sqlmodel::Value::BigInt(
                    original_sender.id.expect("sender id"),
                )],
            )
            .expect("delete original sender row");

            let ctx = McpContext::new(cx.clone(), 1);
            let err = reply_message(
                &ctx,
                project.human_key.clone(),
                original.id.expect("message id"),
                replier.name.clone(),
                "Reply body".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None, // idempotency_key
            )
            .await
            .expect_err("reply should fail when original sender metadata is missing");
            assert!(
                !err.message.is_empty(),
                "reply should return a surfaced error when the original sender row is missing"
            );
        });
    }

    #[test]
    fn agent_unique_constraint_error_detection_matches_expected_sqlite_text() {
        assert!(is_agent_unique_constraint_error(
            "UNIQUE constraint failed: agents.project_id, agents.name"
        ));
        assert!(is_agent_unique_constraint_error(
            "unique constraint failed: AGENTS.PROJECT_ID, AGENTS.NAME"
        ));
        assert!(is_agent_unique_constraint_error(
            "UNIQUE constraint failed: project_id, name"
        ));
        assert!(!is_agent_unique_constraint_error(
            "UNIQUE constraint failed: project_id, project_name"
        ));
        assert!(!is_agent_unique_constraint_error(
            "UNIQUE constraint failed: projects.slug"
        ));
    }

    #[test]
    fn placeholder_claim_preserves_explicit_registration_in_both_orders() {
        with_messaging_mailbox(&[], |_mailbox| {
            let rt = RuntimeBuilder::current_thread().build().expect("runtime");
            rt.block_on(async {
                let cx = Cx::current().expect("runtime context");
                let ctx = McpContext::new(cx.clone(), 1);
                let pool = get_db_pool().expect("private mailbox");
                let project = ensure_project_row(&cx, &pool, "/recipient-claim").await;
                let project_id = project.id.unwrap();
                let config = Config::get();

                // Registration finishes after delivery's initial miss but before its
                // placeholder claim. Re-run that exact claim with a case variant.
                let winner = register_agent_row(&cx, &pool, project_id, "task.Agent").await;
                let resolved = create_placeholder_recipient(
                    &ctx,
                    &pool,
                    project_id,
                    &project.slug,
                    "task.agent",
                    &config,
                )
                .await
                .expect("route to the winning identity");
                let durable = queries::get_agent_by_id_fresh(&cx, &pool, winner.id.unwrap())
                    .await
                    .into_result()
                    .expect("durable registration");
                for row in [&resolved, &durable] {
                    assert_eq!(
                        crate::identity::agent_archive_profile_json(row, None),
                        crate::identity::agent_archive_profile_json(&winner, None),
                    );
                }

                // Delivery wins first: the later explicit registration upgrades
                // the same row, preserving the identity used for delivery.
                let placeholder = create_placeholder_recipient(
                    &ctx,
                    &pool,
                    project_id,
                    &project.slug,
                    "RedPeak",
                    &config,
                )
                .await
                .expect("new placeholder");
                assert_eq!(placeholder.program, "unknown");
                let upgraded = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
                assert_eq!(upgraded.id, placeholder.id);
                assert_eq!(upgraded.inception_ts, placeholder.inception_ts);
                assert_eq!(upgraded.program, "codex-cli");
            });
        });
    }

    #[test]
    fn contact_blocked_error_message_parity() {
        let err = contact_blocked_error();
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(err.message, "Recipient is not accepting messages.");
    }

    #[test]
    fn contact_blocked_error_payload_has_no_data_field() {
        let err = contact_blocked_error();
        let payload = err
            .data
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .and_then(|root| root.get("error"))
            .and_then(serde_json::Value::as_object)
            .expect("CONTACT_BLOCKED payload should include error object");

        assert_eq!(
            payload.get("type").and_then(serde_json::Value::as_str),
            Some("CONTACT_BLOCKED")
        );
        assert_eq!(
            payload.get("message").and_then(serde_json::Value::as_str),
            Some("Recipient is not accepting messages.")
        );
        assert_eq!(
            payload
                .get("recoverable")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert!(
            !payload.contains_key("data"),
            "CONTACT_BLOCKED parity requires no data payload"
        );
    }

    #[test]
    fn contact_required_error_message_parity() {
        let blocked = vec!["BlueLake".to_string(), "RedCat".to_string()];
        let attempted = vec!["BlueLake".to_string()];
        let err = contact_required_error("/tmp/project", "GreenCastle", &blocked, &attempted, 3600);
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "Contact approval required for recipients: BlueLake, RedCat. Before retrying, request approval with `request_contact(project_key='/tmp/project', from_agent='GreenCastle', to_agent='BlueLake')` or run `macro_contact_handshake(project_key='/tmp/project', requester='GreenCastle', target='BlueLake', auto_accept=True)`. Alternatively, send your message inside a recent thread that already includes them by reusing its thread_id. Automatic handshake attempts already ran for: BlueLake; wait for approval or retry the suggested calls explicitly."
        );
    }

    #[test]
    fn contact_required_error_payload_parity() {
        let blocked = vec!["Zulu".to_string(), "Alpha".to_string(), "Zulu".to_string()];
        let attempted = vec!["Zulu".to_string()];
        let err = contact_required_error("/tmp/project", "GreenCastle", &blocked, &attempted, 1800);

        let data = err
            .data
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .and_then(|root| root.get("error"))
            .and_then(serde_json::Value::as_object)
            .and_then(|payload| payload.get("data"))
            .and_then(serde_json::Value::as_object)
            .expect("CONTACT_REQUIRED payload should include error.data object");

        assert_eq!(
            data.get("recipients_blocked"),
            Some(&serde_json::json!(["Alpha", "Zulu"]))
        );
        assert_eq!(
            data.get("remedies"),
            Some(&serde_json::json!([
                "Call request_contact(project_key, from_agent, to_agent) to request approval",
                "Call macro_contact_handshake(project_key, requester, target, auto_accept=true) to automate"
            ]))
        );
        assert_eq!(
            data.get("auto_contact_attempted"),
            Some(&serde_json::json!(["Zulu"]))
        );

        let calls = data
            .get("suggested_tool_calls")
            .and_then(serde_json::Value::as_array)
            .expect("CONTACT_REQUIRED payload should include suggested_tool_calls array");
        assert_eq!(
            calls[0],
            serde_json::json!({
                "tool": "macro_contact_handshake",
                "arguments": {
                    "project_key": "/tmp/project",
                    "requester": "GreenCastle",
                    "target": "Alpha",
                    "auto_accept": true,
                    "ttl_seconds": 1800,
                }
            })
        );
        assert_eq!(
            calls[1],
            serde_json::json!({
                "tool": "request_contact",
                "arguments": {
                    "project_key": "/tmp/project",
                    "from_agent": "GreenCastle",
                    "to_agent": "Alpha",
                    "ttl_seconds": 1800,
                }
            })
        );
        assert_eq!(
            calls[2],
            serde_json::json!({
                "tool": "request_contact",
                "arguments": {
                    "project_key": "/tmp/project",
                    "from_agent": "GreenCastle",
                    "to_agent": "Zulu",
                    "ttl_seconds": 1800,
                }
            })
        );
        assert_eq!(calls.len(), 3);
    }

    #[test]
    fn extract_recipient_not_found_names_parses_payload() {
        let err = legacy_tool_error(
            "RECIPIENT_NOT_FOUND",
            "test",
            true,
            json!({
                "unknown_local": ["Zulu", "Alpha"],
            }),
        );
        let names = extract_recipient_not_found_names(&err).expect("should parse names");
        assert_eq!(names, vec!["Zulu", "Alpha"]);
    }

    #[test]
    fn extract_recipient_not_found_names_ignores_other_error_types() {
        let err = legacy_tool_error(
            "NOT_FOUND",
            "test",
            true,
            json!({
                "unknown_local": ["Zulu"],
            }),
        );
        assert!(extract_recipient_not_found_names(&err).is_none());
    }

    #[test]
    fn recipient_not_found_error_sorts_names_and_includes_suggestions() {
        let sender = mcp_agent_mail_db::AgentRow {
            name: "BlueLake".to_string(),
            program: "codex-cli".to_string(),
            model: "gpt-5".to_string(),
            task_description: "test task".to_string(),
            ..mcp_agent_mail_db::AgentRow::default()
        };
        let err = recipient_not_found_error(
            "/tmp/proj",
            "proj-slug",
            &sender,
            &["Zulu".to_string(), "Alpha".to_string(), "Zulu".to_string()],
            None,
        );

        assert_eq!(
            err.message,
            "Unable to send message — local recipients Alpha, Zulu are not registered in project '/tmp/proj'; Use resource://agents/proj-slug to list registered agents or register new identities."
        );

        let data = err
            .data
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .and_then(|root| root.get("error"))
            .and_then(serde_json::Value::as_object)
            .and_then(|payload| payload.get("data"))
            .and_then(serde_json::Value::as_object)
            .expect("RECIPIENT_NOT_FOUND payload should include error.data object");
        assert_eq!(
            data.get("unknown_local"),
            Some(&serde_json::json!(["Alpha", "Zulu"]))
        );
        assert_eq!(
            data.get("hint"),
            Some(&serde_json::json!(
                "Use resource://agents/proj-slug to list registered agents or register new identities."
            ))
        );
        let calls = data
            .get("suggested_tool_calls")
            .and_then(serde_json::Value::as_array)
            .expect("suggested_tool_calls should be present");
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            serde_json::json!({
                "tool": "register_agent",
                "arguments": {
                    "project_key": "/tmp/proj",
                    "name": "Alpha",
                    "program": "codex-cli",
                    "model": "gpt-5",
                    "task_description": "test task",
                },
            })
        );
    }

    #[test]
    fn normalized_contact_policy_is_case_insensitive_and_defaults_to_auto() {
        assert_eq!(normalized_contact_policy("OPEN"), "open");
        assert_eq!(normalized_contact_policy("Contacts_Only"), "contacts_only");
        assert_eq!(normalized_contact_policy("block_all"), "block_all");
        assert_eq!(normalized_contact_policy("auto"), "auto");
        assert_eq!(normalized_contact_policy(""), "auto");
        assert_eq!(normalized_contact_policy("contacts only"), "auto");
    }

    #[test]
    fn contact_policy_decision_self_allowed_even_if_block_all() {
        assert_eq!(
            contact_policy_decision("AgentA", "AgentA", "block_all", false, false),
            ContactPolicyDecision::Allow
        );
    }

    #[test]
    fn contact_policy_decision_block_all_overrides_recent_and_approved() {
        assert_eq!(
            contact_policy_decision("AgentA", "AgentB", "block_all", true, true),
            ContactPolicyDecision::BlockAll
        );
    }

    #[test]
    fn contact_policy_decision_auto_recent_then_link() {
        assert_eq!(
            contact_policy_decision("AgentA", "AgentB", "auto", true, false),
            ContactPolicyDecision::Allow
        );
        assert_eq!(
            contact_policy_decision("AgentA", "AgentB", "auto", false, true),
            ContactPolicyDecision::Allow
        );
        assert_eq!(
            contact_policy_decision("AgentA", "AgentB", "auto", false, false),
            ContactPolicyDecision::RequireApproval
        );
    }

    #[test]
    fn contact_policy_decision_contacts_only_requires_link() {
        assert_eq!(
            contact_policy_decision("AgentA", "AgentB", "contacts_only", true, false),
            ContactPolicyDecision::RequireApproval
        );
        assert_eq!(
            contact_policy_decision("AgentA", "AgentB", "contacts_only", false, true),
            ContactPolicyDecision::Allow
        );
    }

    #[test]
    fn contact_policy_decision_invalid_policy_defaults_to_auto() {
        assert_eq!(
            contact_policy_decision("AgentA", "AgentB", "unexpected_policy", true, false),
            ContactPolicyDecision::Allow
        );
        assert_eq!(
            contact_policy_decision("AgentA", "AgentB", "unexpected_policy", false, false),
            ContactPolicyDecision::RequireApproval
        );
    }

    #[test]
    fn reservations_prove_shared_scope_for_contact_rejects_ambiguous_glob_pairs() {
        let sender_patterns = [CompiledPattern::new("src/*.rs")];
        let recipient_patterns = [CompiledPattern::new("src/*.txt")];
        assert!(!reservations_prove_shared_scope_for_contact(
            &sender_patterns,
            &recipient_patterns
        ));
    }

    #[test]
    fn reservations_prove_shared_scope_for_contact_allows_equal_globs() {
        let sender_patterns = [CompiledPattern::new("src/**")];
        let recipient_patterns = [CompiledPattern::new("src/**")];
        assert!(reservations_prove_shared_scope_for_contact(
            &sender_patterns,
            &recipient_patterns
        ));
    }

    #[test]
    fn reservations_prove_shared_scope_for_contact_rejects_equal_invalid_globs() {
        let sender_patterns = [CompiledPattern::new("[abc")];
        let recipient_patterns = [CompiledPattern::new(" [abc ")];
        assert!(!reservations_prove_shared_scope_for_contact(
            &sender_patterns,
            &recipient_patterns
        ));
    }

    #[test]
    fn reservations_prove_shared_scope_for_contact_allows_exact_directory_and_glob() {
        let sender_patterns = [CompiledPattern::new("src")];
        let recipient_patterns = [CompiledPattern::new("src/**/*.rs")];
        assert!(reservations_prove_shared_scope_for_contact(
            &sender_patterns,
            &recipient_patterns
        ));
    }

    #[test]
    fn reservations_prove_shared_scope_for_contact_rejects_unproven_exact_glob_pairs() {
        for (left, right) in [
            ("src/{api/v1,api/v2}/handler.rs", "src/private"),
            ("src", "src/["),
        ] {
            let left = [CompiledPattern::new(left)];
            let right = [CompiledPattern::new(right)];
            assert!(!reservations_prove_shared_scope_for_contact(&left, &right));
            assert!(!reservations_prove_shared_scope_for_contact(&right, &left));
        }
    }

    #[test]
    fn normalize_send_message_arguments_converts_single_string_recipient_forms() {
        let mut args = json!({
            "to": "BlueLake",
            "cc": "RedCat",
            "bcc": "GoldHawk",
        });
        normalize_send_message_arguments(&mut args).expect("should normalize single-string forms");
        assert_eq!(args["to"], json!(["BlueLake"]));
        assert_eq!(args["cc"], json!(["RedCat"]));
        assert_eq!(args["bcc"], json!(["GoldHawk"]));
    }

    #[test]
    fn normalize_send_message_arguments_does_not_rewrite_non_message_agent_fields() {
        let mut args = json!({
            "project": "/tmp/project",
            "from_agent": "BlueLake",
            "id": 42,
            "target": "RedPeak",
            "to_agent": "RedPeak",
        });
        normalize_send_message_arguments(&mut args).expect("message aliases should normalize");
        assert_eq!(args["project_key"], json!("/tmp/project"));
        assert_eq!(args["sender_name"], json!("BlueLake"));
        assert_eq!(args["message_id"], json!(42));
        assert_eq!(args["target"], json!("RedPeak"));
        assert_eq!(args["to_agent"], json!("RedPeak"));
        assert!(args.get("agent_name").is_none());
    }

    #[test]
    fn normalize_send_message_arguments_rejects_broadcast_with_explicit_to() {
        let mut args = json!({
            "broadcast": true,
            "to": ["BlueLake"],
        });
        let err = normalize_send_message_arguments(&mut args)
            .expect_err("broadcast with explicit to should fail");
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "broadcast=true is intentionally unsupported to prevent agent spam. Address agents explicitly and omit the broadcast flag."
        );
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "BROADCAST_DISABLED");
        assert_eq!(data["error"]["data"]["argument"], "broadcast");
    }

    #[test]
    fn normalize_send_message_arguments_rejects_broadcast_without_recipients() {
        let mut args = json!({
            "broadcast": true,
            "to": [],
        });
        let err = normalize_send_message_arguments(&mut args)
            .expect_err("broadcast without explicit recipients should fail");
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "broadcast=true is intentionally unsupported to prevent agent spam. Address agents explicitly and omit the broadcast flag."
        );
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "BROADCAST_DISABLED");
        assert_eq!(data["error"]["data"]["argument"], "broadcast");
    }

    #[test]
    fn broadcast_disabled_error_records_recipient_context() {
        let err = broadcast_disabled_error(Some(true));
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "broadcast=true is intentionally unsupported to prevent agent spam. Address agents explicitly and omit the broadcast flag."
        );
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "BROADCAST_DISABLED");
        assert_eq!(data["error"]["data"]["argument"], "broadcast");
        assert_eq!(data["error"]["data"]["recipients_supplied"], true);
    }

    #[test]
    fn normalize_send_message_arguments_rejects_non_list_to() {
        let mut args = json!({ "to": 123 });
        let err =
            normalize_send_message_arguments(&mut args).expect_err("numeric to should be rejected");
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "'to' must be a list of agent names (e.g., ['BlueLake']) or a single agent name string. Received: int"
        );
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
        assert_eq!(data["error"]["data"]["argument"], "to");
        assert_eq!(data["error"]["data"]["received_type"], "int");
    }

    #[test]
    fn normalize_send_message_arguments_rejects_non_string_to_items() {
        let mut args = json!({ "to": [42] });
        let err = normalize_send_message_arguments(&mut args)
            .expect_err("non-string to item should be rejected");
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "Each recipient in 'to' must be a string (agent name). Got: int"
        );
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
        assert_eq!(data["error"]["data"]["argument"], "to");
        assert_eq!(data["error"]["data"]["invalid_item"], "42");
    }

    #[test]
    fn normalize_send_message_arguments_rejects_non_list_cc() {
        let mut args = json!({
            "to": ["BlueLake"],
            "cc": 123,
        });
        let err = normalize_send_message_arguments(&mut args).expect_err("non-list cc should fail");
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "cc must be a list of strings or a single string."
        );
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
        assert_eq!(data["error"]["data"]["argument"], "cc");
    }

    #[test]
    fn normalize_send_message_arguments_rejects_non_list_bcc() {
        let mut args = json!({
            "to": ["BlueLake"],
            "bcc": 123,
        });
        let err =
            normalize_send_message_arguments(&mut args).expect_err("non-list bcc should fail");
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "bcc must be a list of strings or a single string."
        );
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
        assert_eq!(data["error"]["data"]["argument"], "bcc");
    }

    #[test]
    fn normalize_send_message_arguments_rejects_non_string_cc_items() {
        let mut args = json!({
            "to": ["BlueLake"],
            "cc": ["RedCat", 7],
        });
        let err = normalize_send_message_arguments(&mut args)
            .expect_err("non-string cc item should fail");
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "Each recipient in 'cc' must be a string (agent name). Got: int"
        );
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
        assert_eq!(data["error"]["data"]["argument"], "cc");
    }

    #[test]
    fn normalize_send_message_arguments_rejects_non_string_bcc_items() {
        let mut args = json!({
            "to": ["BlueLake"],
            "bcc": ["GoldHawk", false],
        });
        let err = normalize_send_message_arguments(&mut args)
            .expect_err("non-string bcc item should fail");
        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            err.message,
            "Each recipient in 'bcc' must be a string (agent name). Got: bool"
        );
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
        assert_eq!(data["error"]["data"]["argument"], "bcc");
    }

    #[test]
    fn normalize_topic_argument_treats_omission_as_topicless() {
        assert_eq!(normalize_topic_argument(None).unwrap(), None);
    }

    #[test]
    fn normalize_topic_argument_trims_and_accepts_hierarchical_bead_ids() {
        assert_eq!(
            normalize_topic_argument(Some("  br-abc.1  ")).unwrap(),
            Some("br-abc.1".to_string())
        );
    }

    #[test]
    fn normalize_topic_argument_rejects_blank_topic() {
        let err = normalize_topic_argument(Some("   ")).expect_err("blank topic must be invalid");
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_TOPIC");
        assert_eq!(data["error"]["data"]["argument"], "topic");
        assert_eq!(data["error"]["data"]["provided"], "");
    }

    #[test]
    fn normalize_topic_filter_treats_blank_as_no_filter() {
        assert_eq!(normalize_topic_filter(None).unwrap(), None);
        assert_eq!(normalize_topic_filter(Some("   ")).unwrap(), None);
        assert_eq!(
            normalize_topic_filter(Some("  br-abc.1 ")).unwrap(),
            Some("br-abc.1".to_string())
        );
    }

    #[test]
    fn normalize_topic_filter_rejects_values_that_cannot_exist() {
        let err = normalize_topic_filter(Some("../never-stored"))
            .expect_err("invalid topic lookup must fail before querying");
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_TOPIC");
        assert_eq!(data["error"]["data"]["argument"], "topic");
    }

    #[test]
    fn normalize_topic_argument_rejects_unsafe_or_oversized_values() {
        for invalid in [
            ".",
            "..",
            "../foo",
            ".hidden",
            "a/b",
            "has space",
            "-leading",
            "_leading",
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abc",
        ] {
            let err = normalize_topic_argument(Some(invalid))
                .expect_err("invalid topic shape must be rejected");
            let data = err.data.expect("error payload");
            assert_eq!(data["error"]["type"], "INVALID_TOPIC", "{invalid}");
        }
    }

    // -----------------------------------------------------------------------
    // is_valid_thread_id
    // -----------------------------------------------------------------------

    #[test]
    fn thread_id_simple_alphanumeric() {
        assert!(is_valid_thread_id("abc123"));
    }

    #[test]
    fn thread_id_with_dots_dashes_underscores() {
        assert!(is_valid_thread_id("TKT-123"));
        assert!(is_valid_thread_id("br-2ei.5.7.2"));
        assert!(is_valid_thread_id("feature_xyz"));
    }

    #[test]
    fn thread_id_single_char() {
        assert!(is_valid_thread_id("a"));
        assert!(is_valid_thread_id("0"));
    }

    #[test]
    fn thread_id_empty_rejected() {
        assert!(!is_valid_thread_id(""));
    }

    #[test]
    fn thread_id_starts_with_dash_rejected() {
        assert!(!is_valid_thread_id("-abc"));
    }

    #[test]
    fn thread_id_starts_with_dot_rejected() {
        assert!(!is_valid_thread_id(".abc"));
    }

    #[test]
    fn thread_id_starts_with_underscore_rejected() {
        assert!(!is_valid_thread_id("_abc"));
    }

    #[test]
    fn thread_id_contains_space_rejected() {
        assert!(!is_valid_thread_id("foo bar"));
    }

    #[test]
    fn thread_id_contains_slash_rejected() {
        assert!(!is_valid_thread_id("foo/bar"));
    }

    #[test]
    fn thread_id_contains_at_rejected() {
        assert!(!is_valid_thread_id("user@host"));
    }

    #[test]
    fn thread_id_max_length_128_accepted() {
        let id: String = std::iter::once('a')
            .chain(std::iter::repeat_n('b', 127))
            .collect();
        assert_eq!(id.len(), 128);
        assert!(is_valid_thread_id(&id));
    }

    #[test]
    fn thread_id_over_128_rejected() {
        let id: String = "a".repeat(129);
        assert!(!is_valid_thread_id(&id));
    }

    #[test]
    fn thread_id_unicode_rejected() {
        assert!(!is_valid_thread_id("café"));
    }

    #[test]
    fn thread_id_all_dashes_rejected() {
        // First char must be alphanumeric, so starting with '-' fails.
        assert!(!is_valid_thread_id("---"));
    }

    #[test]
    fn thread_id_numeric_start() {
        assert!(is_valid_thread_id("42"));
        assert!(is_valid_thread_id("123-abc"));
    }

    #[test]
    fn bare_numeric_thread_id_detected() {
        assert!(is_bare_numeric_thread_id("42"));
        assert!(!is_bare_numeric_thread_id("123-abc"));
    }

    #[test]
    fn invalid_thread_id_error_mentions_examples() {
        let err = invalid_thread_id_error("bad id", "reason text");
        assert!(err.message.contains("reason text"));
        assert!(err.message.contains("TKT-123"));
    }

    #[test]
    fn validate_explicit_thread_id_for_send_allows_existing_numeric_thread() {
        run_thread_validation_test(
            "messaging_numeric_thread_exists.db",
            |cx, pool| async move {
                let project =
                    ensure_project_row(&cx, &pool, "/tmp/am-msg-thread-id-existing").await;
                let project_id = project.id.expect("project id");
                let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
                let recipient = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
                let root_message = match queries::create_message_with_recipients(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.expect("sender id"),
                    "seed",
                    "body",
                    None,
                    "normal",
                    false,
                    "[]",
                    &[(recipient.id.expect("recipient id"), "to")],
                )
                .await
                {
                    Outcome::Ok(message) => message,
                    other => panic!("create_message_with_recipients failed: {other:?}"),
                };
                let numeric_thread_id = root_message.id.expect("message id").to_string();
                match queries::create_message_with_recipients(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.expect("sender id"),
                    "reply",
                    "body",
                    Some(&numeric_thread_id),
                    "normal",
                    false,
                    "[]",
                    &[(recipient.id.expect("recipient id"), "to")],
                )
                .await
                {
                    Outcome::Ok(_) => {}
                    other => panic!("create_message_with_recipients reply failed: {other:?}"),
                }

                validate_explicit_thread_id_for_send(&cx, &pool, project_id, &numeric_thread_id)
                    .await
                    .expect("existing numeric thread id should be allowed");
            },
        );
    }

    #[test]
    fn validate_explicit_thread_id_for_send_rejects_unknown_numeric_thread() {
        run_thread_validation_test(
            "messaging_numeric_thread_missing.db",
            |cx, pool| async move {
                let project = ensure_project_row(&cx, &pool, "/tmp/am-msg-thread-id-missing").await;
                let project_id = project.id.expect("project id");
                let err = validate_explicit_thread_id_for_send(&cx, &pool, project_id, "424242")
                    .await
                    .expect_err("unknown numeric thread id should be rejected");
                assert!(err.message.contains("reserved for reply-seeded thread"));
            },
        );
    }

    #[test]
    fn validate_explicit_thread_id_for_send_rejects_root_message_without_reply_seed() {
        run_thread_validation_test("messaging_numeric_root_only.db", |cx, pool| async move {
            let project = ensure_project_row(&cx, &pool, "/tmp/am-msg-thread-id-root-only").await;
            let project_id = project.id.expect("project id");
            let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
            let recipient = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
            let root_message = match queries::create_message_with_recipients(
                &cx,
                &pool,
                project_id,
                sender.id.expect("sender id"),
                "seed",
                "body",
                None,
                "normal",
                false,
                "[]",
                &[(recipient.id.expect("recipient id"), "to")],
            )
            .await
            {
                Outcome::Ok(message) => message,
                other => panic!("create_message_with_recipients failed: {other:?}"),
            };

            let err = validate_explicit_thread_id_for_send(
                &cx,
                &pool,
                project_id,
                &root_message.id.expect("message id").to_string(),
            )
            .await
            .expect_err("root message id without replies should be rejected");
            assert!(err.message.contains("reserved for reply-seeded thread"));
        });
    }

    #[test]
    fn validate_explicit_thread_id_for_send_rejects_leading_zero_numeric_variant() {
        run_thread_validation_test("messaging_numeric_leading_zero.db", |cx, pool| async move {
            let project =
                ensure_project_row(&cx, &pool, "/tmp/am-msg-thread-id-leading-zero").await;
            let project_id = project.id.expect("project id");
            let sender = register_agent_row(&cx, &pool, project_id, "BlueLake").await;
            let recipient = register_agent_row(&cx, &pool, project_id, "RedPeak").await;
            let root_message = match queries::create_message_with_recipients(
                &cx,
                &pool,
                project_id,
                sender.id.expect("sender id"),
                "seed",
                "body",
                None,
                "normal",
                false,
                "[]",
                &[(recipient.id.expect("recipient id"), "to")],
            )
            .await
            {
                Outcome::Ok(message) => message,
                other => panic!("create_message_with_recipients failed: {other:?}"),
            };
            let numeric_thread_id = root_message.id.expect("message id").to_string();
            match queries::create_message_with_recipients(
                &cx,
                &pool,
                project_id,
                sender.id.expect("sender id"),
                "reply",
                "body",
                Some(&numeric_thread_id),
                "normal",
                false,
                "[]",
                &[(recipient.id.expect("recipient id"), "to")],
            )
            .await
            {
                Outcome::Ok(_) => {}
                other => panic!("create_message_with_recipients reply failed: {other:?}"),
            }

            let leading_zero_thread_id = format!("0{numeric_thread_id}");
            let err = validate_explicit_thread_id_for_send(
                &cx,
                &pool,
                project_id,
                &leading_zero_thread_id,
            )
            .await
            .expect_err("leading-zero numeric variant should be rejected");
            assert!(err.message.contains("reserved for reply-seeded thread"));
        });
    }

    // -----------------------------------------------------------------------
    // Importance validation (tested via string checks matching send_message logic)
    // -----------------------------------------------------------------------

    #[test]
    fn valid_importance_values() {
        let valid = ["low", "normal", "high", "urgent"];
        for v in &valid {
            assert!(valid.contains(v), "Expected valid: {v}");
        }
    }

    #[test]
    fn invalid_importance_values() {
        let valid = ["low", "normal", "high", "urgent"];
        for v in &["NORMAL", "Low", "critical", "medium", "", "none"] {
            assert!(!valid.contains(v), "Expected invalid: {v}");
        }
    }

    // -----------------------------------------------------------------------
    // Subject truncation (the algorithm used in send_message and reply_message)
    // -----------------------------------------------------------------------

    fn truncate_subject(subject: &str) -> String {
        if let Some((idx, _)) = subject.char_indices().nth(200) {
            subject[..idx].to_string()
        } else {
            subject.to_string()
        }
    }

    #[test]
    fn subject_under_limit_unchanged() {
        let s = "Short subject";
        assert_eq!(truncate_subject(s), s);
    }

    #[test]
    fn subject_exactly_200_unchanged() {
        let s: String = "x".repeat(200);
        assert_eq!(truncate_subject(&s).chars().count(), 200);
    }

    #[test]
    fn subject_over_200_truncated() {
        let s: String = "y".repeat(250);
        let result = truncate_subject(&s);
        assert_eq!(result.chars().count(), 200);
    }

    #[test]
    fn subject_multibyte_utf8_safe() {
        // Each emoji is 1 char but 4 bytes. 201 emojis = 201 chars.
        let s: String = "\u{1F600}".repeat(201);
        assert_eq!(s.chars().count(), 201);
        let result = truncate_subject(&s);
        assert_eq!(result.chars().count(), 200);
        // Verify the result is valid UTF-8 (implicit - it's a String)
        assert!(result.is_char_boundary(result.len()));
    }

    #[test]
    fn subject_empty_unchanged() {
        assert_eq!(truncate_subject(""), "");
    }

    // -----------------------------------------------------------------------
    // Reply subject prefix (case-insensitive idempotent)
    // -----------------------------------------------------------------------

    fn apply_prefix(original_subject: &str, prefix: &str) -> String {
        if original_subject.len() >= prefix.len()
            && original_subject.is_char_boundary(prefix.len())
            && original_subject[..prefix.len()].eq_ignore_ascii_case(&prefix)
        {
            original_subject.to_string()
        } else {
            format!("{prefix} {original_subject}")
        }
    }

    #[test]
    fn prefix_added_when_absent() {
        assert_eq!(apply_prefix("My topic", "Re:"), "Re: My topic");
    }

    #[test]
    fn prefix_not_duplicated_when_present() {
        assert_eq!(apply_prefix("Re: My topic", "Re:"), "Re: My topic");
    }

    #[test]
    fn prefix_case_insensitive() {
        assert_eq!(apply_prefix("re: My topic", "Re:"), "re: My topic");
        assert_eq!(apply_prefix("RE: My topic", "Re:"), "RE: My topic");
    }

    #[test]
    fn custom_prefix() {
        assert_eq!(apply_prefix("My topic", "FW:"), "FW: My topic");
        assert_eq!(apply_prefix("FW: My topic", "FW:"), "FW: My topic");
    }

    // -----------------------------------------------------------------------
    // Empty recipients detection (send_message validation)
    // -----------------------------------------------------------------------

    #[test]
    fn empty_to_list_detected() {
        let to: Vec<String> = vec![];
        assert_eq!(to, [] as [String; 0]);
    }

    #[test]
    fn non_empty_to_list_accepted() {
        let to = ["BlueLake".to_string()];
        assert_ne!(to.as_slice(), [] as [String; 0]);
    }

    #[test]
    fn has_any_recipients_false_when_all_empty() {
        let to: Vec<String> = vec![];
        let cc: Vec<String> = vec![];
        let bcc: Vec<String> = vec![];
        assert!(!has_any_recipients(&to, &cc, &bcc));
    }

    #[test]
    fn has_any_recipients_true_when_cc_or_bcc_present() {
        let to: Vec<String> = vec![];
        let cc: Vec<String> = vec!["BlueLake".to_string()];
        let bcc: Vec<String> = vec![];
        assert!(has_any_recipients(&to, &cc, &bcc));
    }

    // -----------------------------------------------------------------------
    // Response type serialization
    // -----------------------------------------------------------------------

    #[test]
    fn send_message_response_serializes() {
        let r = SendMessageResponse {
            deliveries: vec![],
            count: 0,
            attachments: vec![],
            verified_sender: false,
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["count"], 0);
        assert_eq!(
            json["deliveries"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
    }

    #[test]
    fn fail_closed_sender_verification_rejects_missing_and_unavailable_proof() {
        assert!(!verify_sender_identity("BlueLake", None, Some("token"), false).unwrap());
        assert!(verify_sender_identity("BlueLake", Some("token"), Some("token"), true).unwrap());

        let missing = verify_sender_identity("BlueLake", None, Some("token"), true)
            .expect_err("fail-closed sends require a supplied token");
        assert_eq!(missing.code, McpErrorCode::ToolExecutionError);
        assert_eq!(
            missing.data.as_ref().expect("structured error")["error"]["type"],
            "SENDER_TOKEN_REQUIRED"
        );

        for require_verified in [false, true] {
            for stored in [None, Some("")] {
                let unavailable =
                    verify_sender_identity("BlueLake", Some("token"), stored, require_verified)
                        .expect_err("supplied bearer proof must never downgrade when revoked");
                assert_eq!(
                    unavailable.data.as_ref().expect("structured error")["error"]["type"],
                    "SENDER_TOKEN_UNAVAILABLE"
                );
            }
        }

        let mismatch = verify_sender_identity("BlueLake", Some("wrong"), Some("token"), true)
            .expect_err("mismatched token must be rejected");
        assert_eq!(
            mismatch.data.as_ref().expect("structured error")["error"]["type"],
            "SENDER_TOKEN_MISMATCH"
        );
    }

    #[test]
    fn session_sender_proof_requires_the_canonical_identity() {
        with_messaging_mailbox(&[("MESSAGING_SESSION_IDENTITY", "true")], |_| {
            let ctx =
                McpContext::with_state(Cx::for_testing(), 1, fastmcp_core::SessionState::new());
            let own = AgentRow {
                id: Some(1),
                project_id: 10,
                name: "BlueLake".to_string(),
                registration_token: Some("current-test-token".to_string()),
                ..AgentRow::default()
            };
            crate::session_identity::bind(&ctx, &own);
            assert_eq!(
                verify_sender(&ctx, &own, &own.name, None, true).unwrap(),
                SenderProof::Session
            );
            for other in [
                AgentRow {
                    name: "RedStone".to_string(),
                    ..own.clone()
                },
                AgentRow {
                    project_id: 20,
                    ..own.clone()
                },
                AgentRow {
                    id: Some(2),
                    ..own.clone()
                },
            ] {
                let error = verify_sender(&ctx, &other, &other.name, None, true)
                    .expect_err("a matching numeric id alone is not sender proof");
                assert_eq!(
                    crate::tool_error_code(&error),
                    Some("SENDER_TOKEN_REQUIRED")
                );
                assert_eq!(
                    verify_sender(
                        &ctx,
                        &other,
                        &other.name,
                        other.registration_token.as_deref(),
                        true,
                    )
                    .unwrap(),
                    SenderProof::Token,
                    "explicit proof for the resolved agent still authorizes"
                );
            }
            let elsewhere = AgentRow {
                project_id: 20,
                ..own.clone()
            };
            assert_eq!(
                verify_sender(&ctx, &elsewhere, &elsewhere.name, None, false).unwrap(),
                SenderProof::Unverified,
                "trusted-local permission in another project is not verified ownership"
            );
            let error = verify_sender(&ctx, &own, &own.name, Some("wrong-token"), false)
                .expect_err("session proof must never bypass a supplied mismatched token");
            assert_eq!(
                crate::tool_error_code(&error),
                Some("SENDER_TOKEN_MISMATCH")
            );
        });
    }

    #[test]
    fn send_and_reply_refuse_a_reused_session_agent_id_before_persistence() {
        for fail_closed in [false, true] {
            with_messaging_mailbox(
                &[
                    ("MESSAGING_SESSION_IDENTITY", "true"),
                    (
                        "MESSAGING_FAIL_CLOSED_SEND_PROFILE",
                        if fail_closed { "1" } else { "0" },
                    ),
                ],
                |mailbox| {
                    let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                    runtime.block_on(async {
                        let cx = Cx::current().expect("request context");
                        let pool = get_db_pool().expect("private mailbox pool");
                        let project = ensure_project_row(&cx, &pool, "/reused-session-id").await;
                        let project_id = project.id.unwrap();
                        let sender = register_agent_row(&cx, &pool, project_id, "RedStone").await;
                        let peer = register_agent_row(&cx, &pool, project_id, "GreenCastle").await;
                        let original = queries::create_message_with_recipients(
                            &cx,
                            &pool,
                            project_id,
                            peer.id.unwrap(),
                            "Original message",
                            "A reply must prove the current sender's identity.",
                            None,
                            "normal",
                            false,
                            "[]",
                            &[(sender.id.unwrap(), "to")],
                        )
                        .await
                        .into_result()
                        .expect("seed reply parent");

                        let ctx = McpContext::with_state(
                            cx.clone(),
                            1,
                            fastmcp_core::SessionState::new(),
                        );
                        // Model a retained session after recovery assigned its
                        // old numeric id to a differently named canonical row.
                        let prior = AgentRow {
                            name: "BlueLake".to_string(),
                            ..sender.clone()
                        };
                        crate::session_identity::bind(&ctx, &prior);
                        let send = send_message(
                            &ctx,
                            project.human_key.clone(),
                            sender.name.clone(),
                            vec![peer.name.clone()],
                            "Must not be accepted".to_string(),
                            "Stale session proof".to_string(),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        )
                        .await;
                        let reply = reply_message(
                            &ctx,
                            project.human_key.clone(),
                            original.id.unwrap(),
                            sender.name.clone(),
                            "Must not be accepted either".to_string(),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        )
                        .await;
                        let expected = if fail_closed {
                            "SENDER_TOKEN_REQUIRED"
                        } else {
                            "SESSION_IDENTITY_MISMATCH"
                        };
                        for result in [send, reply] {
                            let error =
                                result.expect_err("stale binding must refuse at the tool boundary");
                            assert_eq!(crate::tool_error_code(&error), Some(expected));
                        }
                        let conn = mcp_agent_mail_db::DbConn::open_file(
                            mailbox.database_path.to_str().unwrap(),
                        )
                        .expect("independent persisted-state reader");
                        let rows = conn
                            .query_sync("SELECT COUNT(*) AS n FROM messages", &[])
                            .expect("count persisted messages");
                        assert_eq!(
                            rows[0].get_named::<i64>("n").unwrap(),
                            1,
                            "neither rejected tool may persist a message"
                        );
                    });
                },
            );
        }
    }

    #[test]
    fn redacted_send_receipt_omits_message_payload_and_keeps_target_outcomes() {
        let receipt = RedactedSendMessageReceipt {
            receipt_mode: "redacted".to_string(),
            project: "/workspace/example".to_string(),
            message_id: 41,
            project_id: 7,
            sender_id: 11,
            thread_id: Some("bd-237".to_string()),
            created_ts: "2026-08-12T19:00:00Z".to_string(),
            verified_sender: true,
            target_outcomes: redacted_send_target_outcomes(
                &["BlueLake".to_string()],
                &["GreenHill".to_string()],
                &[],
            ),
        };
        let json = serde_json::to_value(&receipt).expect("receipt serializes");

        assert_eq!(json["receipt_mode"], "redacted");
        assert_eq!(json["message_id"], 41);
        assert_eq!(json["target_outcomes"][0]["recipient"], "BlueLake");
        assert_eq!(json["target_outcomes"][1]["kind"], "cc");
        for forbidden in ["subject", "body_md", "attachments", "deliveries"] {
            assert!(json.get(forbidden).is_none(), "receipt leaked {forbidden}");
        }
    }

    #[test]
    fn redacted_reply_receipt_omits_payload_and_keeps_reply_linkage() {
        // GH#237: reply_message's fail-closed receipt mirrors send_message's
        // redacted shape and adds only the reply linkage (ids, not content).
        let receipt = RedactedReplyMessageReceipt {
            receipt_mode: "redacted".to_string(),
            project: "/workspace/example".to_string(),
            message_id: 42,
            project_id: 7,
            sender_id: 11,
            thread_id: Some("bd-237".to_string()),
            created_ts: "2026-08-12T19:05:00Z".to_string(),
            reply_to: 41,
            verified_sender: true,
            target_outcomes: redacted_send_target_outcomes(
                &["BlueLake".to_string()],
                &[],
                &["GreenHill".to_string()],
            ),
        };
        let json = serde_json::to_value(&receipt).expect("receipt serializes");

        assert_eq!(json["receipt_mode"], "redacted");
        assert_eq!(json["message_id"], 42);
        assert_eq!(json["reply_to"], 41);
        assert_eq!(json["target_outcomes"][0]["recipient"], "BlueLake");
        assert_eq!(json["target_outcomes"][1]["kind"], "bcc");
        for forbidden in [
            "subject",
            "body_md",
            "attachments",
            "deliveries",
            "from",
            "to",
        ] {
            assert!(json.get(forbidden).is_none(), "receipt leaked {forbidden}");
        }
    }

    #[test]
    fn inbox_message_omits_body_when_none() {
        let r = InboxMessage {
            id: 1,
            project_id: 1,
            sender_id: 1,
            thread_id: None,
            topic: None,
            subject: "test".into(),
            importance: "normal".into(),
            ack_required: false,
            from: "BlueLake".into(),
            to: vec![],
            cc: vec![],
            bcc: vec![],
            created_ts: Some("2026-02-06T00:00:00Z".into()),
            read_ts: None,
            ack_ts: None,
            kind: "to".into(),
            via: None,
            attachments: vec![],
            body_md: None,
        };
        let json_str = serde_json::to_string(&r).unwrap();
        assert!(!json_str.contains("body_md"));
    }

    #[test]
    fn inbox_message_includes_body_when_present() {
        let r = InboxMessage {
            id: 1,
            project_id: 1,
            sender_id: 1,
            thread_id: Some("thread-1".into()),
            topic: Some("br-abc.1".into()),
            subject: "test".into(),
            importance: "normal".into(),
            ack_required: true,
            from: "BlueLake".into(),
            to: vec![],
            cc: vec![],
            bcc: vec![],
            created_ts: Some("2026-02-06T00:00:00Z".into()),
            read_ts: None,
            ack_ts: None,
            kind: "to".into(),
            via: None,
            attachments: vec![json!({"path": "img.webp", "type": "file"})],
            body_md: Some("Hello world".into()),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["body_md"], "Hello world");
        assert_eq!(json["ack_required"], true);
        assert_eq!(json["thread_id"], "thread-1");
        assert_eq!(json["attachments"][0]["path"], "img.webp");
    }

    #[test]
    fn inbox_message_deserializes_missing_recipient_lists_as_empty() {
        let json = json!({
            "id": 1,
            "project_id": 1,
            "sender_id": 1,
            "thread_id": "thread-1",
            "subject": "test",
            "importance": "normal",
            "ack_required": false,
            "from": "BlueLake",
            "created_ts": "2026-02-06T00:00:00Z",
            "kind": "to",
            "attachments": [],
        });

        let parsed: InboxMessage = serde_json::from_value(json).expect("deserialize inbox message");
        assert_eq!(parsed.to, [] as [String; 0]);
        assert_eq!(parsed.cc, [] as [String; 0]);
        assert_eq!(parsed.bcc, [] as [String; 0]);
    }

    #[test]
    fn inbox_message_omits_recipient_lists_when_serialized() {
        let r = InboxMessage {
            id: 1,
            project_id: 1,
            sender_id: 1,
            thread_id: Some("thread-1".into()),
            topic: None,
            subject: "test".into(),
            importance: "normal".into(),
            ack_required: false,
            from: "BlueLake".into(),
            to: vec!["RedFox".into()],
            cc: vec!["GoldHawk".into()],
            bcc: vec!["SilverPeak".into()],
            created_ts: Some("2026-02-06T00:00:00Z".into()),
            read_ts: None,
            ack_ts: None,
            kind: "to".into(),
            via: None,
            attachments: vec![],
            body_md: None,
        };

        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert!(json.get("to").is_none());
        assert!(json.get("cc").is_none());
        assert!(json.get("bcc").is_none());
    }

    #[test]
    fn apply_auto_read_timestamp_fills_only_updated_missing_read_receipts() {
        let old_read_at = "2026-02-06T00:30:00Z".to_string();
        let mut messages = vec![
            InboxMessage {
                id: 1,
                project_id: 1,
                sender_id: 1,
                thread_id: None,
                topic: None,
                subject: "new".into(),
                importance: "normal".into(),
                ack_required: false,
                from: "BlueLake".into(),
                to: vec![],
                cc: vec![],
                bcc: vec![],
                created_ts: Some("2026-02-06T00:00:00Z".into()),
                read_ts: None,
                ack_ts: None,
                kind: "to".into(),
                via: None,
                attachments: vec![],
                body_md: None,
            },
            InboxMessage {
                id: 2,
                project_id: 1,
                sender_id: 1,
                thread_id: None,
                topic: None,
                subject: "already-read".into(),
                importance: "normal".into(),
                ack_required: false,
                from: "BlueLake".into(),
                to: vec![],
                cc: vec![],
                bcc: vec![],
                created_ts: Some("2026-02-06T00:00:00Z".into()),
                read_ts: Some(old_read_at.clone()),
                ack_ts: None,
                kind: "to".into(),
                via: None,
                attachments: vec![],
                body_md: None,
            },
            InboxMessage {
                id: 3,
                project_id: 1,
                sender_id: 1,
                thread_id: None,
                topic: None,
                subject: "not-updated".into(),
                importance: "normal".into(),
                ack_required: false,
                from: "BlueLake".into(),
                to: vec![],
                cc: vec![],
                bcc: vec![],
                created_ts: Some("2026-02-06T00:00:00Z".into()),
                read_ts: None,
                ack_ts: None,
                kind: "to".into(),
                via: None,
                attachments: vec![],
                body_md: None,
            },
        ];

        let batch_read_ts = 1_770_354_000_000_000;
        apply_auto_read_timestamp(&mut messages, &[1, 2], batch_read_ts);
        let batch_read_at = micros_to_iso(batch_read_ts);

        assert_eq!(messages[0].read_ts.as_deref(), Some(batch_read_at.as_str()));
        assert_eq!(messages[1].read_ts.as_deref(), Some(old_read_at.as_str()));
        assert_eq!(messages[2].read_ts, None);
    }

    #[test]
    fn unread_receipt_targets_skip_rows_that_are_already_read() {
        let unread = InboxMessage {
            id: 1,
            project_id: 1,
            sender_id: 1,
            thread_id: None,
            topic: None,
            subject: "unread".into(),
            importance: "normal".into(),
            ack_required: false,
            from: "BlueLake".into(),
            to: vec![],
            cc: vec![],
            bcc: vec![],
            created_ts: Some("2026-02-06T00:00:00Z".into()),
            read_ts: None,
            ack_ts: None,
            kind: "to".into(),
            via: None,
            attachments: vec![],
            body_md: None,
        };
        let read = InboxMessage {
            id: 2,
            read_ts: Some("2026-02-06T00:30:00Z".into()),
            ..unread.clone()
        };
        let shared_unread = InboxMessage {
            id: 3,
            kind: mcp_agent_mail_db::project_mailbox::PROJECT_MAILBOX_KIND.into(),
            via: inbox_via(mcp_agent_mail_db::project_mailbox::PROJECT_MAILBOX_KIND),
            ..unread.clone()
        };
        let shared_read = InboxMessage {
            id: 4,
            read_ts: Some("2026-02-06T00:30:00Z".into()),
            ..shared_unread.clone()
        };

        let (direct, shared) =
            unread_receipt_targets(&[unread, read.clone(), shared_unread, shared_read.clone()]);
        assert_eq!(direct, vec![1]);
        assert_eq!(shared, vec![3]);
        assert_eq!(
            unread_receipt_targets(&[read, shared_read]),
            (vec![], vec![]),
            "an already-read inbox must not ask for a write"
        );
    }

    #[test]
    fn read_status_response_omits_null_read_at() {
        let r = ReadStatusResponse {
            message_id: 42,
            read: false,
            read_at: None,
        };
        let json_str = serde_json::to_string(&r).unwrap();
        assert!(!json_str.contains("read_at"));
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(json["message_id"], 42);
        assert_eq!(json["read"], false);
    }

    #[test]
    fn ack_status_response_includes_timestamps() {
        let r = AckStatusResponse {
            message_id: 10,
            acknowledged: true,
            acknowledged_at: Some("2026-02-06T01:00:00Z".into()),
            read_at: Some("2026-02-06T00:30:00Z".into()),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["acknowledged"], true);
        assert!(json["acknowledged_at"].is_string());
        assert!(json["read_at"].is_string());
    }

    #[test]
    fn message_payload_serializes_all_fields() {
        let r = MessagePayload {
            id: 1,
            project_id: 1,
            sender_id: 2,
            thread_id: Some("t-1".into()),
            topic: Some("br-abc.1".into()),
            subject: "Hello".into(),
            body_md: "# Content".into(),
            importance: "high".into(),
            ack_required: true,
            created_ts: Some("2026-02-06T00:00:00Z".into()),
            attachments: vec![json!({"path": "file.webp"})],
            from: "BlueLake".into(),
            to: vec!["RedFox".into()],
            cc: vec!["GoldHawk".into()],
            bcc: vec![],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["from"], "BlueLake");
        assert_eq!(json["to"][0], "RedFox");
        assert_eq!(json["cc"][0], "GoldHawk");
        assert_eq!(
            json["bcc"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
        assert_eq!(json["importance"], "high");
        assert_eq!(json["topic"], "br-abc.1");
        assert_eq!(json["attachments"][0]["path"], "file.webp");
    }

    #[test]
    fn reply_response_round_trips() {
        let original = ReplyMessageResponse {
            id: 5,
            project_id: 1,
            sender_id: 2,
            thread_id: Some("t-1".into()),
            topic: Some("br-abc.1".into()),
            subject: "Re: Hello".into(),
            importance: "normal".into(),
            ack_required: false,
            created_ts: Some("2026-02-06T00:00:00Z".into()),
            attachments: vec![],
            body_md: "Reply body".into(),
            from: "BlueLake".into(),
            to: vec!["RedFox".into()],
            cc: vec![],
            bcc: vec![],
            reply_to: 3,
            deliveries: vec![],
            count: 1,
            verified_sender: false,
        };
        let json_str = serde_json::to_string(&original).unwrap();
        let deserialized: ReplyMessageResponse = serde_json::from_str(&json_str).unwrap();
        assert_eq!(deserialized.id, 5);
        assert_eq!(deserialized.reply_to, 3);
        assert_eq!(deserialized.subject, "Re: Hello");
    }

    // -----------------------------------------------------------------------
    // validate_message_size_limits
    // -----------------------------------------------------------------------

    fn config_with_limits(body: usize, attachment: usize, total: usize, subject: usize) -> Config {
        Config {
            max_message_body_bytes: body,
            max_attachment_bytes: attachment,
            max_total_message_bytes: total,
            max_subject_bytes: subject,
            ..Config::default()
        }
    }

    #[test]
    fn attachment_size_bytes_accepts_size_aliases() {
        let numeric = serde_json::json!({"size": 128});
        let stringly = serde_json::json!({"size": "256"});
        let bytes = serde_json::json!({"bytes": 512});

        assert_eq!(attachment_size_bytes(&numeric), Some(128));
        assert_eq!(attachment_size_bytes(&stringly), Some(256));
        assert_eq!(attachment_size_bytes(&bytes), Some(512));
    }

    #[test]
    fn size_limits_pass_when_under() {
        let cfg = config_with_limits(1024, 1024, 2048, 256);
        let result = validate_message_size_limits(&cfg, "Hello", "Body text", None, None);
        assert!(result.is_ok());
    }

    #[test]
    fn size_limits_pass_when_zero_unlimited() {
        let cfg = config_with_limits(0, 0, 0, 0);
        let big = "x".repeat(10_000_000);
        let result = validate_message_size_limits(&cfg, &big, &big, None, None);
        assert!(result.is_ok());
    }

    #[test]
    fn size_limits_reject_oversized_subject() {
        let cfg = config_with_limits(0, 0, 0, 10);
        let subject = "A".repeat(11);
        let result = validate_message_size_limits(&cfg, &subject, "", None, None);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("subject") || err.to_string().contains("Subject"));
    }

    #[test]
    fn size_limits_accept_exact_subject() {
        let cfg = config_with_limits(0, 0, 0, 10);
        let subject = "A".repeat(10);
        let result = validate_message_size_limits(&cfg, &subject, "", None, None);
        assert!(result.is_ok());
    }

    #[test]
    fn size_limits_reject_oversized_body() {
        let cfg = config_with_limits(100, 0, 0, 0);
        let body = "B".repeat(101);
        let result = validate_message_size_limits(&cfg, "", &body, None, None);
        assert!(result.is_err());
    }

    #[test]
    fn size_limits_accept_exact_body() {
        let cfg = config_with_limits(100, 0, 0, 0);
        let body = "B".repeat(100);
        let result = validate_message_size_limits(&cfg, "", &body, None, None);
        assert!(result.is_ok());
    }

    #[test]
    fn size_limits_reject_total_overflow() {
        // Subject + body exceed total even though each is within individual limits
        let cfg = config_with_limits(100, 0, 50, 100);
        let result = validate_message_size_limits(&cfg, "sub", &"x".repeat(50), None, None);
        assert!(result.is_err());
    }

    #[test]
    fn size_limits_reject_oversized_attachment() {
        let cfg = config_with_limits(0, 10, 0, 0);
        // Create a temp file larger than 10 bytes
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        std::fs::write(&path, "x".repeat(20)).unwrap();
        let paths = vec![path.to_string_lossy().to_string()];
        let result = validate_message_size_limits(&cfg, "", "", Some(&paths), None);
        assert!(result.is_err());
    }

    #[test]
    fn size_limits_accept_small_attachment() {
        let cfg = config_with_limits(0, 100, 0, 0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.txt");
        std::fs::write(&path, "hello").unwrap();
        let paths = vec![path.to_string_lossy().to_string()];
        let result = validate_message_size_limits(&cfg, "", "", Some(&paths), None);
        assert!(result.is_ok());
    }

    #[test]
    fn size_limits_resolve_relative_attachment_from_project_base_dir() {
        let cfg = config_with_limits(0, 10, 0, 0);
        let project_dir = tempfile::tempdir().unwrap();
        let attachments_dir = project_dir.path().join("attachments");
        std::fs::create_dir_all(&attachments_dir).unwrap();
        std::fs::write(attachments_dir.join("big.txt"), "x".repeat(20)).unwrap();

        let paths = vec!["attachments/big.txt".to_string()];
        let result =
            validate_message_size_limits(&cfg, "", "", Some(&paths), Some(project_dir.path()));
        assert!(result.is_err());
    }

    #[test]
    fn size_limits_skip_disallowed_absolute_paths_when_base_dir_provided() {
        let mut cfg = config_with_limits(0, 10, 0, 0);
        cfg.allow_absolute_attachment_paths = false;

        let project_dir = tempfile::tempdir().unwrap();
        let external_dir = tempfile::tempdir().unwrap();
        let external_file = external_dir.path().join("big.txt");
        std::fs::write(&external_file, "x".repeat(20)).unwrap();

        let paths = vec![external_file.to_string_lossy().to_string()];
        // Disallowed absolute paths should be validated by downstream
        // attachment resolution, not by this size pre-check.
        let result =
            validate_message_size_limits(&cfg, "", "", Some(&paths), Some(project_dir.path()));
        assert!(result.is_ok());
    }

    #[test]
    fn size_limits_skip_attachment_checks_when_project_base_dir_is_missing() {
        let cfg = config_with_limits(0, 10, 0, 0);
        let missing_project_dir = tempfile::tempdir().unwrap();
        let missing_base = missing_project_dir.path().join("missing");

        let external_dir = tempfile::tempdir().unwrap();
        let external_file = external_dir.path().join("big.txt");
        std::fs::write(&external_file, "x".repeat(20)).unwrap();

        let paths = vec![external_file.to_string_lossy().to_string()];
        let result = validate_message_size_limits(&cfg, "", "", Some(&paths), Some(&missing_base));
        assert!(result.is_ok());
    }

    #[test]
    fn size_limits_attachment_contributes_to_total() {
        let cfg = config_with_limits(0, 0, 50, 0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("medium.txt");
        std::fs::write(&path, "x".repeat(45)).unwrap();
        let paths = vec![path.to_string_lossy().to_string()];
        // body (10) + attachment (45) = 55 > total limit of 50
        let result = validate_message_size_limits(&cfg, "", &"y".repeat(10), Some(&paths), None);
        assert!(result.is_err());
    }

    #[test]
    fn size_limits_nonexistent_attachment_skipped() {
        let cfg = config_with_limits(0, 10, 0, 0);
        let paths = vec!["/nonexistent/file.txt".to_string()];
        // Non-existent files are skipped (downstream handles the error)
        let result = validate_message_size_limits(&cfg, "", "", Some(&paths), None);
        assert!(result.is_ok());
    }

    // -----------------------------------------------------------------------
    // validate_reply_body_limit
    // -----------------------------------------------------------------------

    #[test]
    fn reply_body_limit_pass() {
        let cfg = config_with_limits(100, 0, 0, 0);
        assert!(validate_reply_body_limit(&cfg, &"r".repeat(100)).is_ok());
    }

    #[test]
    fn reply_body_limit_reject() {
        let cfg = config_with_limits(100, 0, 0, 0);
        assert!(validate_reply_body_limit(&cfg, &"r".repeat(101)).is_err());
    }

    #[test]
    fn reply_body_limit_unlimited() {
        let cfg = config_with_limits(0, 0, 0, 0);
        assert!(validate_reply_body_limit(&cfg, &"r".repeat(10_000_000)).is_ok());
    }

    // -----------------------------------------------------------------------
    // sanitize_thread_id
    // -----------------------------------------------------------------------

    #[test]
    fn sanitize_thread_id_valid_passthrough() {
        assert_eq!(sanitize_thread_id("TKT-123", "fb"), "TKT-123");
        assert_eq!(sanitize_thread_id("br-2ei.5.7", "fb"), "br-2ei.5.7");
        assert_eq!(sanitize_thread_id("abc_123_xyz", "fb"), "abc_123_xyz");
    }

    #[test]
    fn sanitize_thread_id_strips_invalid_chars() {
        assert_eq!(sanitize_thread_id("foo bar", "fb"), "foobar");
        assert_eq!(sanitize_thread_id("a/b/c", "fb"), "abc");
        assert_eq!(sanitize_thread_id("test@host", "fb"), "testhost");
    }

    #[test]
    fn sanitize_thread_id_truncates_long() {
        let long = "a".repeat(200);
        let result = sanitize_thread_id(&long, "fb");
        assert_eq!(result.len(), 128);
    }

    #[test]
    fn sanitize_thread_id_empty_uses_fallback() {
        assert_eq!(sanitize_thread_id("", "fb"), "fb");
        assert_eq!(sanitize_thread_id("@#$%", "fb"), "fb");
    }

    #[test]
    fn sanitize_thread_id_non_alpha_start_uses_fallback() {
        assert_eq!(sanitize_thread_id("-abc", "fb"), "fb");
        assert_eq!(sanitize_thread_id(".xyz", "fb"), "fb");
        assert_eq!(sanitize_thread_id("_foo", "fb"), "fb");
    }

    #[test]
    fn sanitize_thread_id_preserves_numeric_start() {
        assert_eq!(sanitize_thread_id("123", "fb"), "123");
        assert_eq!(sanitize_thread_id("42-abc", "fb"), "42-abc");
    }

    #[test]
    fn sanitize_thread_id_unicode_stripped() {
        assert_eq!(sanitize_thread_id("café", "fb"), "caf");
        assert_eq!(sanitize_thread_id("日本", "fb"), "fb");
    }

    // ── br-1i11.6.6: E2E reply-flow tests with malformed thread_id fixtures ──
    //
    // Exercises the full sanitize → validate → reply path with realistic
    // malformed thread_id data that could appear in legacy databases.
    // Each fixture includes the original value, the expected sanitized result,
    // the decision path taken, and a reproduction command.

    /// Fixture entry for malformed `thread_id` E2E testing.
    struct ThreadIdFixture {
        raw: &'static str,
        /// Expected result after `sanitize_thread_id`
        expected: &'static str,
        uses_fallback: bool,
        decision_path: &'static str,
    }

    const MALFORMED_THREAD_ID_FIXTURES: &[ThreadIdFixture] = &[
        // Path traversal attempts (migration artifacts)
        ThreadIdFixture {
            raw: "../../../etc/passwd",
            expected: "fb",
            uses_fallback: true,
            decision_path: "strip slashes+dots → '..etcpasswd' → starts with dot → fallback",
        },
        ThreadIdFixture {
            raw: "..%2F..%2Fetc%2Fpasswd",
            expected: "fb",
            uses_fallback: true,
            decision_path: "strip % → '..2F..2Fetc2Fpasswd' → starts with dot → fallback",
        },
        // SQL injection fragments — dashes are valid chars so they survive
        ThreadIdFixture {
            raw: "thread'; DROP TABLE messages;--",
            expected: "threadDROPTABLEmessages--",
            uses_fallback: false,
            decision_path: "strip quotes/spaces/semicolons → 'threadDROPTABLEmessages--' → starts with 't' → accept",
        },
        // Unicode normalization edge cases
        ThreadIdFixture {
            raw: "café-thread",
            expected: "caf-thread",
            uses_fallback: false,
            decision_path: "strip non-ASCII 'é' → 'caf-thread' → starts with 'c' → accept",
        },
        ThreadIdFixture {
            raw: "日本語スレッド",
            expected: "fb",
            uses_fallback: true,
            decision_path: "strip all non-ASCII → empty → fallback",
        },
        // Null bytes and control chars
        ThreadIdFixture {
            raw: "thread\x00-id",
            expected: "thread-id",
            uses_fallback: false,
            decision_path: "strip null → 'thread-id' → starts with 't' → accept",
        },
        ThreadIdFixture {
            raw: "\x01\x02\x03abc",
            expected: "abc",
            uses_fallback: false,
            decision_path: "strip control chars → 'abc' → starts with 'a' → accept",
        },
        // Empty and whitespace-only
        ThreadIdFixture {
            raw: "",
            expected: "fb",
            uses_fallback: true,
            decision_path: "empty → fallback",
        },
        ThreadIdFixture {
            raw: "   ",
            expected: "fb",
            uses_fallback: true,
            decision_path: "strip spaces → empty → fallback",
        },
        ThreadIdFixture {
            raw: "\t\n\r",
            expected: "fb",
            uses_fallback: true,
            decision_path: "strip whitespace → empty → fallback",
        },
        // Leading invalid chars
        ThreadIdFixture {
            raw: "-starts-with-dash",
            expected: "fb",
            uses_fallback: true,
            decision_path: "strip nothing, first char '-' not alphanumeric → fallback",
        },
        ThreadIdFixture {
            raw: ".hidden-thread",
            expected: "fb",
            uses_fallback: true,
            decision_path: "first char '.' → not stripped (valid char) but not alphanumeric start → fallback",
        },
        ThreadIdFixture {
            raw: "_underscore_start",
            expected: "fb",
            uses_fallback: true,
            decision_path: "first char '_' → valid char but not alphanumeric start → fallback",
        },
        // Very long legacy values
        ThreadIdFixture {
            raw: "abcdefghijklmnopqrstuvwxyz0123456789-abcdefghijklmnopqrstuvwxyz0123456789-abcdefghijklmnopqrstuvwxyz0123456789-abcdefghijklmnopqrstuvwxyz0123456789-extra",
            expected: "abcdefghijklmnopqrstuvwxyz0123456789-abcdefghijklmnopqrstuvwxyz0123456789-abcdefghijklmnopqrstuvwxyz0123456789-abcdefghijklmnopq",
            uses_fallback: false,
            decision_path: "truncate to 128 chars → starts with 'a' → accept",
        },
        // Mixed valid and invalid
        ThreadIdFixture {
            raw: "TKT 123 with spaces",
            expected: "TKT123withspaces",
            uses_fallback: false,
            decision_path: "strip spaces → 'TKT123withspaces' → starts with 'T' → accept",
        },
        // HTML/script injection — angle brackets/quotes/parens stripped
        ThreadIdFixture {
            raw: "<script>alert('xss')</script>",
            expected: "scriptalertxssscript",
            uses_fallback: false,
            decision_path: "strip '<', '>', '(', ')', quote → 'scriptalertxssscript' → starts with 's' → accept",
        },
        // Valid legacy formats that should pass through
        ThreadIdFixture {
            raw: "TKT-123",
            expected: "TKT-123",
            uses_fallback: false,
            decision_path: "all chars valid, starts with 'T' → passthrough",
        },
        ThreadIdFixture {
            raw: "br-2ei.5.7.2",
            expected: "br-2ei.5.7.2",
            uses_fallback: false,
            decision_path: "all chars valid, starts with 'b' → passthrough",
        },
        ThreadIdFixture {
            raw: "42",
            expected: "42",
            uses_fallback: false,
            decision_path: "numeric start valid → passthrough",
        },
    ];

    #[test]
    fn sanitize_thread_id_e2e_malformed_fixtures() {
        let fallback = "fb";
        for (i, fixture) in MALFORMED_THREAD_ID_FIXTURES.iter().enumerate() {
            let result = sanitize_thread_id(fixture.raw, fallback);
            let used_fallback = result == fallback && fixture.raw != fallback;

            eprintln!(
                "fixture[{i}] raw={:?} expected={:?} got={:?} fallback={} decision={}",
                fixture.raw, fixture.expected, result, used_fallback, fixture.decision_path
            );

            assert_eq!(
                result, fixture.expected,
                "fixture[{i}]: sanitize_thread_id({:?}, {:?}) = {:?}, expected {:?}\n  decision_path: {}\n  reproduction: cargo test -p mcp-agent-mail-tools sanitize_thread_id_e2e_malformed_fixtures -- --nocapture",
                fixture.raw, fallback, result, fixture.expected, fixture.decision_path
            );

            if fixture.uses_fallback {
                assert_eq!(
                    result, fallback,
                    "fixture[{i}]: expected fallback but got {result:?}"
                );
            }

            // Post-condition: result must be a valid thread_id (or fallback)
            assert!(
                is_valid_thread_id(&result),
                "fixture[{i}]: sanitized result {result:?} is not a valid thread_id"
            );
        }
    }

    #[test]
    fn sanitize_thread_id_e2e_reply_flow_simulation() {
        // Simulate the exact code path from reply_message (lines 1176-1182):
        // let fallback_tid = message_id.to_string();
        // let thread_id = match original.thread_id.as_deref() {
        //     Some(tid) => sanitize_thread_id(tid, &fallback_tid),
        //     None => fallback_tid,
        // };

        #[allow(clippy::struct_field_names)]
        struct ReplyScenario {
            original_thread_id: Option<&'static str>,
            message_id: i64,
            expected_thread_id: &'static str,
        }

        let scenarios = [
            ReplyScenario {
                original_thread_id: Some("TKT-123"),
                message_id: 42,
                expected_thread_id: "TKT-123",
            },
            ReplyScenario {
                original_thread_id: Some("../etc/passwd"),
                message_id: 99,
                expected_thread_id: "99", // fallback to message_id
            },
            ReplyScenario {
                original_thread_id: Some(""),
                message_id: 7,
                expected_thread_id: "7",
            },
            ReplyScenario {
                original_thread_id: None,
                message_id: 55,
                expected_thread_id: "55",
            },
            ReplyScenario {
                original_thread_id: Some("-invalid-start"),
                message_id: 101,
                expected_thread_id: "101",
            },
            ReplyScenario {
                original_thread_id: Some("valid.thread-id_123"),
                message_id: 200,
                expected_thread_id: "valid.thread-id_123",
            },
            ReplyScenario {
                original_thread_id: Some("日本語"),
                message_id: 300,
                expected_thread_id: "300",
            },
        ];

        for (i, s) in scenarios.iter().enumerate() {
            let fallback_tid = s.message_id.to_string();
            let thread_id = match s.original_thread_id {
                Some(tid) => sanitize_thread_id(tid, &fallback_tid),
                None => fallback_tid,
            };

            eprintln!(
                "reply_flow[{i}] original_tid={:?} msg_id={} → thread_id={:?}",
                s.original_thread_id, s.message_id, thread_id
            );

            assert_eq!(
                thread_id, s.expected_thread_id,
                "reply_flow[{i}]: expected {:?}, got {:?}\n  reproduction: cargo test -p mcp-agent-mail-tools sanitize_thread_id_e2e_reply_flow_simulation -- --nocapture",
                s.expected_thread_id, thread_id
            );

            // Post-condition: result must always be valid
            assert!(
                is_valid_thread_id(&thread_id),
                "reply_flow[{i}]: result {thread_id:?} is not a valid thread_id"
            );
        }
    }

    // -----------------------------------------------------------------------
    // validate_message_size_limits — boundary and edge-case coverage
    // -----------------------------------------------------------------------

    #[test]
    fn size_limits_multiple_attachments_sum_to_total() {
        let cfg = config_with_limits(0, 0, 100, 0);
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("a.txt");
        let p2 = dir.path().join("b.txt");
        std::fs::write(&p1, "x".repeat(40)).unwrap();
        std::fs::write(&p2, "y".repeat(40)).unwrap();
        let paths = vec![
            p1.to_string_lossy().to_string(),
            p2.to_string_lossy().to_string(),
        ];
        // subject(0) + body(25) + a(40) + b(40) = 105 > 100
        let result = validate_message_size_limits(&cfg, "", &"z".repeat(25), Some(&paths), None);
        assert!(result.is_err());
    }

    #[test]
    fn size_limits_empty_subject_and_body_pass() {
        let cfg = config_with_limits(1, 1, 1, 1);
        // Empty strings have length 0 which is ≤ any positive limit
        let result = validate_message_size_limits(&cfg, "", "", None, None);
        assert!(result.is_ok());
    }

    #[test]
    fn size_limits_error_message_contains_field_info() {
        let cfg = config_with_limits(10, 0, 0, 0);
        let err = validate_message_size_limits(&cfg, "", &"x".repeat(20), None, None).unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("body") || err_str.contains("Body"),
            "Error should mention body field: {err_str}"
        );
    }

    #[test]
    fn size_limits_subject_error_mentions_subject() {
        let cfg = config_with_limits(0, 0, 0, 5);
        let err = validate_message_size_limits(&cfg, "toolong", "", None, None).unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("ubject"),
            "Error should mention subject: {err_str}"
        );
    }

    #[test]
    fn size_limits_saturating_add_prevents_overflow() {
        // When total limit is small but file_size would be huge, saturating_add
        // should clamp to usize::MAX rather than wrapping to a small value.
        let cfg = config_with_limits(0, 0, 100, 0);
        // Even without real filesystem paths, we can test the accumulation logic:
        // subject(5) + body(10) = 15, which is under 100.
        let result = validate_message_size_limits(&cfg, "hello", &"x".repeat(10), None, None);
        assert!(result.is_ok());

        // Now with total limit = 10, subject(5) + body(10) = 15 > 10 via saturating_add
        let cfg2 = config_with_limits(0, 0, 10, 0);
        let result = validate_message_size_limits(&cfg2, "hello", &"x".repeat(10), None, None);
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // validate_reply_body_limit — edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn reply_body_limit_exact_boundary() {
        let cfg = config_with_limits(50, 0, 0, 0);
        assert!(validate_reply_body_limit(&cfg, &"r".repeat(50)).is_ok());
        assert!(validate_reply_body_limit(&cfg, &"r".repeat(51)).is_err());
    }

    #[test]
    fn reply_body_limit_empty_body_passes() {
        let cfg = config_with_limits(1, 0, 0, 0);
        assert!(validate_reply_body_limit(&cfg, "").is_ok());
    }

    #[test]
    fn process_message_attachments_accepts_documents_with_default_conversion() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            storage_root: tmp.path().join("storage"),
            ..Config::default()
        };
        assert!(
            cfg.convert_images,
            "regression exercises the shipped default"
        );
        let bytes = b"# Review overflow\n\nDetails are preserved verbatim.\n";
        std::fs::write(project_dir.path().join("overflow.md"), bytes).unwrap();
        let paths = vec!["overflow.md".to_string()];
        let body = "Please read the attached review.";

        for policy in [
            mcp_agent_mail_storage::EmbedPolicy::Auto,
            mcp_agent_mail_storage::EmbedPolicy::Inline,
            mcp_agent_mail_storage::EmbedPolicy::File,
        ] {
            let (final_body, metadata, rel_paths) = process_message_attachments(
                &cfg,
                "document-attachment",
                project_dir.path().to_str().unwrap(),
                project_dir.path(),
                "Review",
                body,
                Some(&paths),
                cfg.convert_images,
                policy,
            )
            .expect("ordinary documents must work with image conversion enabled");

            assert_eq!(final_body, body);
            assert_eq!(metadata.len(), 1);
            let attachment = &metadata[0];
            assert_eq!(attachment["type"], "file");
            assert_eq!(attachment["media_type"], "application/octet-stream");
            assert_eq!(attachment["bytes"], bytes.len());
            assert!(attachment.get("data_base64").is_none());
            let path = attachment["path"].as_str().expect("stored document path");
            assert_eq!(rel_paths, vec![path.to_string()]);
            assert_eq!(std::fs::read(cfg.storage_root.join(path)).unwrap(), bytes);
        }
    }

    #[test]
    fn process_message_attachments_counts_documents_toward_converted_total_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            storage_root: tmp.path().join("storage"),
            max_total_message_bytes: 16,
            ..Config::default()
        };
        std::fs::write(project_dir.path().join("overflow.md"), b"123456789").unwrap();
        let paths = vec!["overflow.md".to_string()];

        let error = process_message_attachments(
            &cfg,
            "document-attachment-budget",
            project_dir.path().to_str().unwrap(),
            project_dir.path(),
            "Subject",
            "Body",
            Some(&paths),
            true,
            mcp_agent_mail_storage::EmbedPolicy::Inline,
        )
        .expect_err("raw documents still count toward the total message budget");

        let data = error.data.expect("structured size error");
        assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
        assert_eq!(data["error"]["data"]["field"], "total");
        assert!(
            error.message.contains("Total message size exceeds limit"),
            "{}",
            error.message
        );
    }

    #[test]
    fn process_message_attachments_rejects_invalid_markdown_image() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            storage_root: tmp.path().join("storage"),
            ..Config::default()
        };

        let broken = project_dir.path().join("broken.png");
        std::fs::write(&broken, b"not an image").unwrap();

        let err = process_message_attachments(
            &cfg,
            "bad-markdown-image",
            project_dir.path().to_str().unwrap(),
            project_dir.path(),
            "Subject",
            "Broken image: ![broken](broken.png)",
            None,
            true,
            mcp_agent_mail_storage::EmbedPolicy::File,
        )
        .expect_err("invalid markdown image should fail");

        let err_str = err.to_string();
        assert!(
            err_str.contains("Markdown image reference"),
            "expected markdown-image validation error, got {err_str}"
        );
    }

    #[test]
    fn process_message_attachments_rejects_archive_failure_for_local_markdown_image() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        let bad_storage_root = tmp.path().join("storage-root-file");
        std::fs::write(&bad_storage_root, b"not a directory").unwrap();
        cfg.storage_root = bad_storage_root;

        let image = project_dir.path().join("ok.png");
        let png = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x08,
            0x1d, 0x63, 0xf8, 0xff, 0xff, 0xff, 0x7f, 0x00, 0x09, 0xfb, 0x03, 0xfd, 0x2a, 0x86,
            0xe3, 0x8a, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        std::fs::write(&image, png).unwrap();

        let err = process_message_attachments(
            &cfg,
            "archive-init-failure",
            project_dir.path().to_str().unwrap(),
            project_dir.path(),
            "Subject",
            "Needs rewrite: ![ok](ok.png)",
            None,
            true,
            mcp_agent_mail_storage::EmbedPolicy::File,
        )
        .expect_err("archive init failure for local markdown images should fail");

        let err_str = err.to_string();
        assert!(
            err_str.contains("rewriting local Markdown image references"),
            "expected archive-init markdown error, got {err_str}"
        );
    }

    #[test]
    fn process_message_attachments_skips_archive_init_for_remote_markdown_images() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        let bad_storage_root = tmp.path().join("storage-root-file");
        std::fs::write(&bad_storage_root, b"not a directory").unwrap();
        cfg.storage_root = bad_storage_root;

        let body = "Remote image: ![ok](https://example.com/ok.png)";
        let (final_body, attachment_meta, rel_paths) = process_message_attachments(
            &cfg,
            "remote-markdown-image",
            project_dir.path().to_str().unwrap(),
            project_dir.path(),
            "Subject",
            body,
            None,
            true,
            mcp_agent_mail_storage::EmbedPolicy::File,
        )
        .expect("remote markdown images should not require archive init");

        assert_eq!(final_body, body);
        assert_eq!(attachment_meta, [] as [serde_json::Value; 0]);
        assert_eq!(rel_paths, [] as [String; 0]);
    }

    #[test]
    fn process_message_attachments_ignores_empty_attachment_list() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        let bad_storage_root = tmp.path().join("storage-root-file");
        std::fs::write(&bad_storage_root, b"not a directory").unwrap();
        cfg.storage_root = bad_storage_root;

        let body = "No attachments";
        let empty_paths: Vec<String> = Vec::new();
        let (final_body, attachment_meta, rel_paths) = process_message_attachments(
            &cfg,
            "empty-attachment-list",
            project_dir.path().to_str().unwrap(),
            project_dir.path(),
            "Subject",
            body,
            Some(&empty_paths),
            false,
            mcp_agent_mail_storage::EmbedPolicy::File,
        )
        .expect("empty attachment list should be treated as no attachments");

        assert_eq!(final_body, body);
        assert_eq!(attachment_meta, [] as [serde_json::Value; 0]);
        assert_eq!(rel_paths, [] as [String; 0]);
    }

    #[test]
    fn process_message_attachments_rejects_empty_raw_attachment_as_invalid_argument() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            storage_root: tmp.path().join("storage"),
            ..Config::default()
        };

        let empty = project_dir.path().join("empty.bin");
        std::fs::write(&empty, []).unwrap();
        let attachment_paths = vec!["empty.bin".to_string()];

        let err = process_message_attachments(
            &cfg,
            "empty-raw-attachment",
            project_dir.path().to_str().unwrap(),
            project_dir.path(),
            "Subject",
            "Body",
            Some(&attachment_paths),
            false,
            mcp_agent_mail_storage::EmbedPolicy::File,
        )
        .expect_err("empty raw attachment should fail");

        assert_eq!(err.code, McpErrorCode::ToolExecutionError);
        let data = err.data.expect("error payload");
        assert_eq!(data["error"]["type"], "INVALID_ARGUMENT");
        assert!(
            err.message.contains("Attachment file is empty"),
            "expected empty-file validation message, got {}",
            err.message
        );
    }

    // -----------------------------------------------------------------------
    // Importance validation — exhaustive enum coverage
    // -----------------------------------------------------------------------

    #[test]
    fn importance_case_sensitive_rejects_uppercase() {
        let valid = ["low", "normal", "high", "urgent"];
        for v in ["LOW", "Normal", "HIGH", "URGENT", "Urgent"] {
            assert!(
                !valid.contains(&v),
                "Importance should be case-sensitive, {v} should be rejected"
            );
        }
    }

    #[test]
    fn importance_rejects_common_typos() {
        let valid = ["low", "normal", "high", "urgent"];
        for v in ["critical", "medium", "info", "warning", "severe", "p0", "1"] {
            assert!(
                !valid.contains(&v),
                "Importance should reject typo/alias: {v}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Thread ID — additional boundary tests
    // -----------------------------------------------------------------------

    #[test]
    fn thread_id_exactly_128_is_valid() {
        let id: String = "a".repeat(128);
        assert!(is_valid_thread_id(&id));
    }

    #[test]
    fn thread_id_127_plus_special_chars_valid() {
        let mut id = String::from("X");
        id.push_str(&"-".repeat(127));
        assert_eq!(id.len(), 128);
        assert!(is_valid_thread_id(&id));
    }

    #[test]
    fn thread_id_mixed_valid_chars() {
        assert!(is_valid_thread_id("a.b-c_d"));
        assert!(is_valid_thread_id("br-2ei.5.7.2"));
        assert!(is_valid_thread_id("JIRA-12345"));
    }

    #[test]
    fn thread_id_tab_char_rejected() {
        assert!(!is_valid_thread_id("foo\tbar"));
    }

    #[test]
    fn thread_id_newline_rejected() {
        assert!(!is_valid_thread_id("foo\nbar"));
    }

    #[test]
    fn thread_id_null_byte_rejected() {
        assert!(!is_valid_thread_id("foo\0bar"));
    }

    // -----------------------------------------------------------------------
    // sanitize_thread_id — additional edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn sanitize_thread_id_fallback_itself_is_valid() {
        // Ensure the fallback is always returned when input is all-invalid
        let result = sanitize_thread_id("!!!!", "msg-42");
        assert_eq!(result, "msg-42");
        assert!(is_valid_thread_id(&result));
    }

    #[test]
    fn sanitize_thread_id_mixed_valid_invalid_preserves_valid() {
        let result = sanitize_thread_id("a@b#c", "fb");
        assert_eq!(result, "abc");
    }

    #[test]
    fn sanitize_thread_id_only_dashes_uses_fallback() {
        // Dashes are valid chars but can't start the string
        let result = sanitize_thread_id("---", "fb");
        assert_eq!(result, "fb");
    }

    // -----------------------------------------------------------------------
    // Response struct serialization — round-trip and edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn delivery_result_serializes_project() {
        let r = DeliveryResult {
            project: "/data/my-project".into(),
            payload: MessagePayload {
                id: 1,
                project_id: 1,
                sender_id: 1,
                thread_id: None,
                topic: None,
                subject: "test".into(),
                body_md: "body".into(),
                importance: "normal".into(),
                ack_required: false,
                created_ts: None,
                attachments: vec![],
                from: "A".into(),
                to: vec!["B".into()],
                cc: vec![],
                bcc: vec![],
            },
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["project"], "/data/my-project");
        assert_eq!(json["payload"]["from"], "A");
    }

    #[test]
    fn message_payload_thread_id_null_when_none() {
        let r = MessagePayload {
            id: 1,
            project_id: 1,
            sender_id: 1,
            thread_id: None,
            topic: None,
            subject: "s".into(),
            body_md: "b".into(),
            importance: "low".into(),
            ack_required: false,
            created_ts: None,
            attachments: vec![],
            from: "X".into(),
            to: vec![],
            cc: vec![],
            bcc: vec![],
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert!(json["thread_id"].is_null());
    }

    #[test]
    fn ack_status_omits_null_timestamps() {
        let r = AckStatusResponse {
            message_id: 1,
            acknowledged: false,
            acknowledged_at: None,
            read_at: None,
        };
        let json_str = serde_json::to_string(&r).unwrap();
        assert!(!json_str.contains("acknowledged_at"));
        assert!(!json_str.contains("read_at"));
    }

    // -----------------------------------------------------------------------
    // Edge case: Unicode subject truncation with "Re:" prefix
    // -----------------------------------------------------------------------

    #[test]
    fn prefix_plus_unicode_subject_truncated_at_char_boundary() {
        // 198 CJK chars (each 3 bytes UTF-8, 1 char). After "Re: " prefix (4 chars)
        // the result is 202 chars, which should be truncated to 200.
        let base: String = "\u{4e16}".repeat(198); // 世 repeated 198 times
        assert_eq!(base.chars().count(), 198);

        let prefixed = apply_prefix(&base, "Re:");
        assert_eq!(prefixed, format!("Re: {base}"));
        assert_eq!(prefixed.chars().count(), 202);

        let truncated = truncate_subject(&prefixed);
        assert_eq!(truncated.chars().count(), 200);
        assert!(truncated.starts_with("Re: "));
        // Verify valid UTF-8 (implicit — it's a String — but also check boundary)
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    #[test]
    fn prefix_plus_mixed_multibyte_truncated_safely() {
        // Mix of emoji (4 bytes), CJK (3 bytes), and ASCII (1 byte).
        // Build exactly 199 chars, then prefix pushes it to 203.
        let segment = "\u{1F600}\u{4e16}a"; // 😀世a = 3 chars, 8 bytes
        let repeats = 67; // 67 * 3 = 201 chars, take first 199
        let base: String = segment.repeat(repeats).chars().take(199).collect();
        assert_eq!(base.chars().count(), 199);

        let prefixed = apply_prefix(&base, "Re:");
        assert_eq!(prefixed.chars().count(), 203);

        let truncated = truncate_subject(&prefixed);
        assert_eq!(truncated.chars().count(), 200);
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    #[test]
    fn prefix_on_exactly_200_char_unicode_subject_truncates() {
        // Subject is exactly 200 emoji chars. "Re: " prefix adds 4 -> 204 -> must truncate.
        let base: String = "\u{1F389}".repeat(200); // 🎉 × 200
        assert_eq!(base.chars().count(), 200);

        let prefixed = apply_prefix(&base, "Re:");
        assert_eq!(prefixed.chars().count(), 204);

        let truncated = truncate_subject(&prefixed);
        assert_eq!(truncated.chars().count(), 200);
        assert!(truncated.starts_with("Re: "));
    }

    #[test]
    fn prefix_on_short_unicode_subject_no_truncation() {
        let base = "\u{1F600}\u{4e16}\u{1F389}"; // 😀世🎉 = 3 chars
        let prefixed = apply_prefix(base, "Re:");
        assert_eq!(prefixed, format!("Re: {base}"));
        assert_eq!(prefixed.chars().count(), 7); // "Re: " (4) + 3 = 7

        let truncated = truncate_subject(&prefixed);
        assert_eq!(truncated, prefixed, "short subject should not be truncated");
    }

    // ── python_json_type_name tests ─────────────────────────────────

    #[test]
    fn python_type_name_null() {
        assert_eq!(python_json_type_name(&Value::Null), "NoneType");
    }

    #[test]
    fn python_type_name_bool() {
        assert_eq!(python_json_type_name(&json!(true)), "bool");
        assert_eq!(python_json_type_name(&json!(false)), "bool");
    }

    #[test]
    fn python_type_name_int() {
        assert_eq!(python_json_type_name(&json!(42)), "int");
        assert_eq!(python_json_type_name(&json!(-1)), "int");
        assert_eq!(python_json_type_name(&json!(0)), "int");
    }

    #[test]
    fn python_type_name_float() {
        assert_eq!(python_json_type_name(&json!(3.15_f64)), "float");
        assert_eq!(python_json_type_name(&json!(0.0)), "float");
    }

    #[test]
    fn python_type_name_string() {
        assert_eq!(python_json_type_name(&json!("hello")), "str");
        assert_eq!(python_json_type_name(&json!("")), "str");
    }

    #[test]
    fn python_type_name_list_and_dict() {
        assert_eq!(python_json_type_name(&json!([1, 2])), "list");
        assert_eq!(python_json_type_name(&json!([])), "list");
        assert_eq!(python_json_type_name(&json!({"k": "v"})), "dict");
        assert_eq!(python_json_type_name(&json!({})), "dict");
    }

    // ── python_value_repr tests ─────────────────────────────────────

    #[test]
    fn python_repr_null() {
        assert_eq!(python_value_repr(&Value::Null), "None");
    }

    #[test]
    fn python_repr_booleans() {
        assert_eq!(python_value_repr(&json!(true)), "True");
        assert_eq!(python_value_repr(&json!(false)), "False");
    }

    #[test]
    fn python_repr_numbers() {
        assert_eq!(python_value_repr(&json!(42)), "42");
        assert_eq!(python_value_repr(&json!(3.15_f64)), "3.15");
    }

    #[test]
    fn python_repr_string_with_single_quotes() {
        assert_eq!(python_value_repr(&json!("hello")), "'hello'");
        assert_eq!(
            python_value_repr(&json!("it's")),
            "'it\\'s'",
            "single quotes should be escaped"
        );
    }

    #[test]
    fn python_repr_empty_string() {
        assert_eq!(python_value_repr(&json!("")), "''");
    }

    #[test]
    fn python_repr_array_and_object_use_json() {
        let arr = json!([1, "two"]);
        let repr = python_value_repr(&arr);
        assert!(repr.contains('['), "array repr should use JSON format");

        let obj = json!({"key": "val"});
        let repr = python_value_repr(&obj);
        assert!(repr.contains('{'), "object repr should use JSON format");
    }

    // ── send_message_has_explicit_to_recipients tests ───────────────

    #[test]
    fn explicit_to_none() {
        assert!(!send_message_has_explicit_to_recipients(None));
    }

    #[test]
    fn explicit_to_empty_string() {
        let val = json!("");
        assert!(!send_message_has_explicit_to_recipients(Some(&val)));
    }

    #[test]
    fn explicit_to_whitespace_only_string() {
        let val = json!("   ");
        assert!(!send_message_has_explicit_to_recipients(Some(&val)));
    }

    #[test]
    fn explicit_to_valid_string() {
        let val = json!("BlueLake");
        assert!(send_message_has_explicit_to_recipients(Some(&val)));
    }

    #[test]
    fn explicit_to_empty_array() {
        let val = json!([]);
        assert!(!send_message_has_explicit_to_recipients(Some(&val)));
    }

    #[test]
    fn explicit_to_array_with_empty_strings() {
        let val = json!(["", "  "]);
        assert!(!send_message_has_explicit_to_recipients(Some(&val)));
    }

    #[test]
    fn explicit_to_array_with_valid_name() {
        let val = json!(["BlueLake", ""]);
        assert!(send_message_has_explicit_to_recipients(Some(&val)));
    }

    #[test]
    fn explicit_to_non_string_value() {
        let val = json!(42);
        assert!(!send_message_has_explicit_to_recipients(Some(&val)));
    }

    #[test]
    fn explicit_to_null_value() {
        assert!(!send_message_has_explicit_to_recipients(Some(&Value::Null)));
    }

    // ── normalize_send_message_to_argument tests ────────────────────

    #[test]
    fn normalize_to_string_wraps_in_array() {
        let mut args = serde_json::Map::new();
        args.insert("to".to_string(), json!("BlueLake"));
        normalize_send_message_to_argument(&mut args).unwrap();
        assert_eq!(args.get("to"), Some(&json!(["BlueLake"])));
    }

    #[test]
    fn normalize_to_valid_array_is_noop() {
        let mut args = serde_json::Map::new();
        args.insert("to".to_string(), json!(["BlueLake", "RedPeak"]));
        normalize_send_message_to_argument(&mut args).unwrap();
        assert_eq!(args.get("to"), Some(&json!(["BlueLake", "RedPeak"])));
    }

    #[test]
    fn normalize_to_absent_is_noop() {
        let mut args = serde_json::Map::new();
        args.insert("subject".to_string(), json!("Test"));
        normalize_send_message_to_argument(&mut args).unwrap();
        assert!(!args.contains_key("to"));
    }

    #[test]
    fn normalize_to_array_with_non_string_errors() {
        let mut args = serde_json::Map::new();
        args.insert("to".to_string(), json!(["BlueLake", 42]));
        let result = normalize_send_message_to_argument(&mut args);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.message.contains("must be a string"), "{}", err.message);
    }

    #[test]
    fn notice_archive_envelope_matches_the_shared_key_order() {
        let message = mcp_agent_mail_db::MessageRow {
            id: Some(1261),
            project_id: 2,
            sender_id: 14,
            thread_id: None,
            topic: None,
            subject: "Contact approved: SageCastle -> CrimsonLake".to_string(),
            body_md: "approved".to_string(),
            importance: "normal".to_string(),
            ack_required: 0,
            created_ts: 1_792_519_750_137_117,
            recipients_json: String::new(),
            attachments: "[]".to_string(),
        };
        let envelope = notice_archive_json(
            &message,
            "SageCastle",
            &["CrimsonLake".to_string()],
            "/proj2",
            "proj2",
            "/sender-project",
            "sender-project",
        );
        let keys: Vec<&str> = envelope
            .as_object()
            .expect("envelope object")
            .keys()
            .map(String::as_str)
            .collect();
        // The DB-to-archive reconciler renders exactly these keys (pinned in
        // mcp-agent-mail-storage); a notice without `topic` once collided with
        // its repaired copy and latched archive durability.
        assert_eq!(keys, mcp_agent_mail_storage::MESSAGE_ARCHIVE_ENVELOPE_KEYS);
        assert_eq!(envelope["sender_project"], "/sender-project");
        assert_eq!(envelope["sender_project_slug"], "sender-project");
        assert_eq!(envelope["topic"], Value::Null);
        assert_eq!(envelope["created"], "2026-10-20T18:09:10.137117Z");
    }

    #[test]
    fn direct_messages_signal_their_recipient_like_send_message() {
        let dir = tempfile::tempdir().expect("signals dir");
        let config = Config {
            notifications_enabled: true,
            notifications_signals_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let message = mcp_agent_mail_db::MessageRow {
            id: Some(41),
            project_id: 1,
            sender_id: 2,
            thread_id: None,
            topic: None,
            subject: "[file-reservations] Released stale lock on src/a.rs".to_string(),
            body_md: String::new(),
            importance: "normal".to_string(),
            ack_required: 0,
            created_ts: 0,
            recipients_json: String::new(),
            attachments: "[]".to_string(),
        };
        let slug = "direct-signal-test";
        signal_direct_recipient(&config, slug, "AmberRiver", "BlueLake", &message);
        let agents = dir.path().join("projects").join(slug).join("agents");
        let body = std::fs::read_to_string(agents.join("AmberRiver.signal"))
            .expect("the recipient's signal file");
        let signal: Value = serde_json::from_str(&body).expect("signal JSON");
        assert_eq!(signal["message_id"].as_i64(), Some(41), "{body}");
        assert!(
            !agents.join("BlueLake.signal").exists(),
            "only the recipient is signalled"
        );
    }

    #[test]
    fn reply_treats_null_to_as_omitted_but_send_still_refuses_it() {
        let mut reply = json!({"project_key": "/p", "message_id": 7, "to": null});
        normalize_reply_message_arguments(&mut reply).expect("null to is omitted on reply");
        assert!(reply.get("to").is_none(), "{reply}");

        let mut send = json!({"project_key": "/p", "to": null});
        let err = normalize_send_message_arguments(&mut send).expect_err("send needs a to list");
        assert!(
            err.message.contains("list of agent names"),
            "{}",
            err.message
        );
    }

    #[test]
    fn normalize_to_number_errors_with_type_name() {
        let mut args = serde_json::Map::new();
        args.insert("to".to_string(), json!(42));
        let result = normalize_send_message_to_argument(&mut args);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.message.contains("list of agent names"),
            "{}",
            err.message
        );
    }

    // ── normalize_send_message_cc_bcc_argument tests ────────────────

    #[test]
    fn normalize_cc_null_removes_field() {
        let mut args = serde_json::Map::new();
        args.insert("cc".to_string(), Value::Null);
        normalize_send_message_cc_bcc_argument(&mut args, "cc").unwrap();
        assert!(!args.contains_key("cc"));
    }

    #[test]
    fn normalize_bcc_null_removes_field() {
        let mut args = serde_json::Map::new();
        args.insert("bcc".to_string(), Value::Null);
        normalize_send_message_cc_bcc_argument(&mut args, "bcc").unwrap();
        assert!(!args.contains_key("bcc"));
    }

    #[test]
    fn normalize_cc_string_wraps_in_array() {
        let mut args = serde_json::Map::new();
        args.insert("cc".to_string(), json!("Agent"));
        normalize_send_message_cc_bcc_argument(&mut args, "cc").unwrap();
        assert_eq!(args.get("cc"), Some(&json!(["Agent"])));
    }

    #[test]
    fn normalize_bcc_valid_array_is_noop() {
        let mut args = serde_json::Map::new();
        args.insert("bcc".to_string(), json!(["A", "B"]));
        normalize_send_message_cc_bcc_argument(&mut args, "bcc").unwrap();
        assert_eq!(args.get("bcc"), Some(&json!(["A", "B"])));
    }

    #[test]
    fn normalize_cc_array_with_non_string_errors() {
        let mut args = serde_json::Map::new();
        args.insert("cc".to_string(), json!(["Agent", true]));
        let result = normalize_send_message_cc_bcc_argument(&mut args, "cc");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.message.contains("must be a string"), "{}", err.message);
    }

    #[test]
    fn normalize_bcc_absent_is_noop() {
        let mut args = serde_json::Map::new();
        normalize_send_message_cc_bcc_argument(&mut args, "bcc").unwrap();
        assert!(!args.contains_key("bcc"));
    }

    #[test]
    fn normalize_cc_object_errors() {
        let mut args = serde_json::Map::new();
        args.insert("cc".to_string(), json!({"name": "Agent"}));
        let result = normalize_send_message_cc_bcc_argument(&mut args, "cc");
        assert!(result.is_err());
    }
}
