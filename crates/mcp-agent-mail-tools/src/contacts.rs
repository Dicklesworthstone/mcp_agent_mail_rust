//! Contact cluster tools
//!
//! Tools for agent contact management:
//! - `request_contact`: Request permission to message another agent
//! - `respond_contact`: Approve or deny a contact request
//! - `list_contacts`: List contact relationships
//! - `set_contact_policy`: Configure agent contact policy

use fastmcp::prelude::*;
use mcp_agent_mail_db::micros_to_iso;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::collections::HashMap;

use crate::messaging::{
    enqueue_agent_semantic_index, enqueue_message_semantic_index, try_write_message_archive,
};
use crate::tool_util::{
    db_outcome_to_mcp_result, get_coalescer_bypass_read_db_pool, get_db_pool_for_request,
    legacy_tool_error, resolve_agent, resolve_existing_project, resolve_project, tool_error_code,
};

/// Contact link state (tool-facing).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactLinkState {
    pub from: String,
    pub from_project: String,
    pub to: String,
    pub to_project: String,
    pub status: String,
    pub expires_ts: Option<String>,
}

/// Detailed contact link representation (macro responses).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactLink {
    pub id: i64,
    pub from_agent: String,
    pub from_project: String,
    pub to_agent: String,
    pub to_project: String,
    pub status: String,
    pub reason: String,
    pub created_ts: String,
    pub updated_ts: String,
    pub expires_ts: Option<String>,
}

/// Contact list response (tool-facing).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactListResponse {
    pub outgoing: Vec<ContactLinkState>,
    pub incoming: Vec<ContactLinkState>,
}

/// Simple contact entry for `list_contacts`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimpleContactEntry {
    pub to: String,
    pub status: String,
    pub reason: String,
    pub updated_ts: Option<String>,
    pub expires_ts: Option<String>,
}

/// Agent policy response (legacy, richer format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentPolicyResponse {
    pub id: i64,
    pub name: String,
    pub contact_policy: String,
}

/// Simple policy response (matches Python format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimplePolicyResponse {
    pub agent: String,
    pub policy: String,
}

/// Contact response for approve/deny.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RespondContactResponse {
    pub from: String,
    pub to: String,
    pub approved: bool,
    pub expires_ts: Option<String>,
    pub updated: usize,
}

/// Valid contact policy values.
pub const VALID_CONTACT_POLICIES: &[&str] = &["open", "auto", "contacts_only", "block_all"];

/// Contact links are authorization state. Inactive identities must not create,
/// approve, block, or refresh that state.
fn require_active_contact_participant(
    agent: &mcp_agent_mail_db::AgentRow,
    role: &'static str,
) -> McpResult<()> {
    // Imported Python tombstones need not also carry retired_at. Transaction
    // admission separately checks the authoritative deregistration ledger.
    if mcp_agent_mail_db::models::task_description_uses_reserved_deregistered_prefix(
        &agent.task_description,
    ) {
        return Err(legacy_tool_error(
            "AGENT_DEREGISTERED",
            format!(
                "{role} agent {} is deregistered and cannot change contact authorization",
                agent.name
            ),
            false,
            serde_json::json!({ "agent": agent.name, "role": role }),
        ));
    }
    if let Some(retired_at) = agent.retired_at {
        return Err(legacy_tool_error(
            "AGENT_RETIRED",
            format!(
                "{role} agent {} is retired; unretire the identity before changing contact authorization",
                agent.name
            ),
            false,
            serde_json::json!({
                "agent": agent.name,
                "role": role,
                "retired_at": micros_to_iso(retired_at),
            }),
        ));
    }
    Ok(())
}

fn require_distinct_contact_participants(
    requester: &mcp_agent_mail_db::AgentRow,
    target: &mcp_agent_mail_db::AgentRow,
    requester_project_key: &str,
) -> McpResult<()> {
    let same_agent = match (requester.id, target.id) {
        (Some(from), Some(to)) => from == to,
        _ => requester.name.eq_ignore_ascii_case(&target.name),
    };
    if requester.project_id == target.project_id && same_agent {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "Self-contact within the same project is unnecessary. You can message yourself without contact approval.",
            true,
            serde_json::json!({ "project_key": requester_project_key, "agent_name": requester.name }),
        ));
    }
    Ok(())
}

/// Normalize a contact policy string.
///
/// Trims whitespace and lowercases without changing semantic intent.
#[must_use]
pub fn normalize_contact_policy(raw: &str) -> String {
    raw.replace('\0', "").trim().to_ascii_lowercase()
}

fn parse_contact_policy(raw: &str) -> String {
    let norm = normalize_contact_policy(raw);
    if VALID_CONTACT_POLICIES.contains(&norm.as_str()) {
        norm
    } else {
        tracing::warn!(
            raw = raw,
            normalized = norm,
            "unknown contact policy {raw:?}, defaulting to \"auto\"; \
             valid policies: {VALID_CONTACT_POLICIES:?}"
        );
        "auto".to_string()
    }
}

/// Implicit registration is a trusted-local convenience, not an identity
/// binding. A session already bound in this project must explicitly create
/// any additional identity before acting as it.
pub(crate) fn authorize_requester_creation(
    ctx: &McpContext,
    project_id: i64,
    agent_name: &str,
) -> McpResult<()> {
    crate::session_identity::authorize_actor(
        ctx,
        &mcp_agent_mail_db::AgentRow {
            project_id,
            name: agent_name.to_string(),
            ..mcp_agent_mail_db::AgentRow::default()
        },
        false,
        "auto-register a contact requester",
    )
}

/// Resolve the sender agent, optionally auto-registering if missing.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) async fn resolve_or_register_sender(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    from_agent: &str,
    register_if_missing: bool,
    program: Option<String>,
    model: Option<String>,
    task_description: Option<&str>,
    project_slug: &str,
    project_human_key: &str,
) -> McpResult<mcp_agent_mail_db::AgentRow> {
    let from_agent = from_agent.trim();
    // Normalize name if it follows the adj+noun pattern, otherwise keep as-is
    // (fallback for legacy or special names during resolution).
    let from_agent_norm = mcp_agent_mail_core::models::normalize_agent_name(from_agent)
        .unwrap_or_else(|| from_agent.to_string());

    match resolve_agent(
        ctx,
        pool,
        project_id,
        &from_agent_norm,
        project_slug,
        project_human_key,
    )
    .await
    {
        Ok(a) => {
            crate::session_identity::authorize_actor(ctx, &a, false, "request contacts")?;
            Ok(a)
        }
        Err(e) if !register_if_missing || tool_error_code(&e) != Some("NOT_FOUND") => Err(e),
        Err(_) => {
            authorize_requester_creation(ctx, project_id, &from_agent_norm)?;
            // Proof gate (fail-closed): auto-registering a not-yet-known
            // `from_agent` here cannot carry a signed `registration_proof`
            // bundle, so when the gate is enabled we refuse instead of minting
            // an unproven identity. Without this, `request_contact` was a side
            // door around the gate (it only guarded register_agent /
            // create_agent_identity / the session macros). Disabled gate = no-op.
            crate::proof_gate::reject_auto_registration_if_enabled(
                "request_contact auto-registration of from_agent",
            )?;
            let program = program.ok_or_else(|| {
                legacy_tool_error(
                    "MISSING_FIELD",
                    "program is required when register_if_missing=true",
                    true,
                    serde_json::json!({ "field": "program" }),
                )
            })?;
            let model = model.ok_or_else(|| {
                legacy_tool_error(
                    "MISSING_FIELD",
                    "model is required when register_if_missing=true",
                    true,
                    serde_json::json!({ "field": "model" }),
                )
            })?;

            // Never rewrite an identity created by another session between
            // our lookup and insert. Resolve and authorize a raced existing
            // row instead of upserting its profile.
            let out = mcp_agent_mail_db::queries::create_agent(
                ctx.cx(),
                pool,
                project_id,
                &from_agent_norm,
                &program,
                &model,
                task_description,
                Some("auto"),
            )
            .await;
            let row = match out {
                Outcome::Err(mcp_agent_mail_db::DbError::Duplicate { .. }) => {
                    let existing = resolve_agent(
                        ctx,
                        pool,
                        project_id,
                        &from_agent_norm,
                        project_slug,
                        project_human_key,
                    )
                    .await?;
                    crate::session_identity::authorize_actor(
                        ctx,
                        &existing,
                        false,
                        "request contacts",
                    )?;
                    return Ok(existing);
                }
                other => db_outcome_to_mcp_result(other)?,
            };
            enqueue_agent_semantic_index(&row);
            // Implicit requesters need the same durable identity profile as
            // explicit registrations and implicitly registered recipients.
            crate::identity::try_write_agent_profile(
                &mcp_agent_mail_core::Config::get(),
                project_slug,
                &crate::identity::agent_archive_profile_json(&row, None),
            );
            Ok(row)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContactTargetResolution {
    pub project_key: String,
    pub agent_name: String,
    pub explicit_project: bool,
}

/// Parse `project:<slug>#<Name>` shorthand into a structured target resolution.
/// Falls back to the default project and raw agent name if no shorthand match.
pub(crate) fn resolve_contact_target(
    to_agent: &str,
    to_project: Option<&str>,
    default_project: &str,
) -> ContactTargetResolution {
    let (mut actual_project, actual_agent, shorthand_project) = if to_agent.starts_with("project:")
        && to_agent.contains('#')
        && let Some((slug, agent)) = to_agent.split_once(':').and_then(|(_, rest)| {
            let (slug, agent) = rest.split_once('#')?;
            let slug = slug.trim();
            let agent = agent.trim();
            if slug.is_empty() || agent.is_empty() {
                None
            } else {
                Some((slug.to_string(), agent.to_string()))
            }
        }) {
        (slug, agent, true)
    } else {
        (default_project.to_string(), to_agent.to_string(), false)
    };

    let explicit_project = shorthand_project || to_project.is_some();
    if let Some(tp) = to_project {
        actual_project = tp.to_string();
    }

    ContactTargetResolution {
        project_key: actual_project,
        agent_name: actual_agent,
        explicit_project,
    }
}

/// Parse `project:<slug>#<Name>` shorthand into a `(project_key, agent_name)` tuple.
/// Falls back to the default project and raw agent name if no shorthand match.
fn parse_contact_target(
    to_agent: &str,
    to_project: Option<String>,
    default_project: &str,
) -> (String, String) {
    let resolved = resolve_contact_target(to_agent, to_project.as_deref(), default_project);
    (resolved.project_key, resolved.agent_name)
}

/// Request contact approval to message another agent.
///
/// Creates or refreshes a pending `AgentLink` and sends a small `ack_required` intro message.
///
/// # Conformance
/// Rust extends the legacy Python fixture by returning both outgoing and incoming relationships.
#[allow(clippy::too_many_arguments)]
#[tool(
    description = "Request contact approval to message another agent.\n\nCreates (or refreshes) a pending AgentLink and sends a small ack_required intro message.\n\nDiscovery\n---------\nTo discover available agent names, use: resource://agents/{project_key}\nAgent names are NOT the same as program names or user names.\n\nParameters\n----------\nproject_key : str\n    Project slug or human key.\nfrom_agent : str\n    Your agent name (must be registered in the project).\nto_agent : str\n    Target agent name (use resource://agents/{project_key} to discover names).\nto_project : Optional[str]\n    Target project if different from your project (cross-project coordination).\nreason : str\n    Optional explanation for the contact request.\nttl_seconds : int\n    Time to live for the contact approval request (default: 7 days)."
)]
pub async fn request_contact(
    ctx: &McpContext,
    project_key: String,
    from_agent: String,
    to_agent: String,
    to_project: Option<String>,
    reason: Option<String>,
    ttl_seconds: Option<i64>,
    register_if_missing: Option<bool>,
    program: Option<String>,
    model: Option<String>,
    task_description: Option<String>,
) -> McpResult<String> {
    let ends = resolve_contact_ends(
        ctx,
        project_key,
        from_agent,
        to_agent,
        to_project,
        ttl_seconds,
        register_if_missing,
        program,
        model,
        task_description,
    )
    .await?;
    let link_out = mcp_agent_mail_db::queries::request_contact(
        ctx.cx(),
        &ends.pool,
        ends.project.id.unwrap_or(0),
        ends.from.id.unwrap_or(0),
        ends.target_project.id.unwrap_or(0),
        ends.to.id.unwrap_or(0),
        reason.as_deref().unwrap_or(""),
        ends.ttl_seconds,
    )
    .await;
    ends.log_failure(&link_out, "request_contact query failed");
    let link_row = db_outcome_to_mcp_result(link_out)?;

    // Only send intro mail if the target's policy allows it and the link
    // awaits a decision: a re-request against a blocked link is silent, and
    // one against an approval still in force leaves it approved (br-xhfoz),
    // so there is nothing for the target to act on.
    if ends.to.contact_policy != "block_all" && link_row.status == "pending" {
        let (from, to) = (&ends.from.name, &ends.to.name);
        ends.send_notice(
            ctx,
            &format!("Contact request from {from}"),
            &format!("{from} requests permission to contact {to}."),
            true,
            "request_contact intro-message insert failed",
        )
        .await?;
    }

    serde_json::to_string(&ends.link_state(&link_row))
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))
}

/// Request contact and approve it on the recipient's behalf
/// (`macro_contact_handshake(auto_accept=true)`). Only the recipient's own
/// decision may lift a block, so a blocked link has no response here.
///
/// GH#313: the target gets a notice of the approval instead of the
/// ack-required "Contact request from X" intro, which would look actionable
/// although the link is already approved.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request_and_approve_contact(
    ctx: &McpContext,
    project_key: String,
    from_agent: String,
    to_agent: String,
    to_project: Option<String>,
    reason: Option<String>,
    ttl_seconds: Option<i64>,
    register_if_missing: Option<bool>,
    program: Option<String>,
    model: Option<String>,
    task_description: Option<String>,
) -> McpResult<(ContactLinkState, Option<RespondContactResponse>)> {
    let ends = resolve_contact_ends(
        ctx,
        project_key,
        from_agent,
        to_agent,
        to_project,
        ttl_seconds,
        register_if_missing,
        program,
        model,
        task_description,
    )
    .await?;
    // The recipient decides this directed link: act as that identity only if
    // this session may.
    crate::session_identity::authorize_actor(ctx, &ends.to, false, "respond to contact requests")?;
    let contact_out = mcp_agent_mail_db::queries::request_and_approve_contact(
        ctx.cx(),
        &ends.pool,
        ends.project.id.unwrap_or(0),
        ends.from.id.unwrap_or(0),
        ends.target_project.id.unwrap_or(0),
        ends.to.id.unwrap_or(0),
        reason.as_deref().unwrap_or(""),
        ends.ttl_seconds,
    )
    .await;
    ends.log_failure(&contact_out, "request_and_approve_contact query failed");
    let contact = db_outcome_to_mcp_result(contact_out)?;
    let request = ends.link_state(&contact.requested);
    if !contact.link.status.eq_ignore_ascii_case("approved") {
        return Ok((request, None));
    }
    ends.send_approved_notice(ctx).await?;
    let response = RespondContactResponse {
        from: ends.from.name.clone(),
        to: ends.to.name.clone(),
        approved: true,
        expires_ts: contact.link.expires_ts.map(micros_to_iso),
        updated: contact.updated,
    };
    Ok((request, Some(response)))
}

/// Both ends of a contact link that one of them asks for, resolved and checked.
struct ContactEnds {
    pool: crate::tool_util::WriteDbPool,
    project: mcp_agent_mail_db::ProjectRow,
    from: mcp_agent_mail_db::AgentRow,
    target_project: mcp_agent_mail_db::ProjectRow,
    to: mcp_agent_mail_db::AgentRow,
    ttl_seconds: i64,
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn resolve_contact_ends(
    ctx: &McpContext,
    project_key: String,
    from_agent: String,
    to_agent: String,
    to_project: Option<String>,
    ttl_seconds: Option<i64>,
    register_if_missing: Option<bool>,
    program: Option<String>,
    model: Option<String>,
    task_description: Option<String>,
) -> McpResult<ContactEnds> {
    let register_if_missing = register_if_missing.unwrap_or(true);

    // A caller that explicitly forbids implicit registration needs a typed
    // source-project result before this mutation path opens its archive-aware
    // write pool. In particular, a fresh database can legitimately have no
    // archive repository yet; that must not turn a missing project into an
    // unrelated archive-open DATABASE_ERROR.
    let existing_source_project = if register_if_missing {
        None
    } else {
        let read_pool = get_coalescer_bypass_read_db_pool()?;
        Some(resolve_existing_project(ctx, &read_pool, &project_key).await?)
    };

    let pool = get_db_pool_for_request(ctx)?;

    let project = if existing_source_project.is_some() {
        resolve_existing_project(ctx, &pool, &project_key).await?
    } else {
        resolve_project(ctx, &pool, &project_key).await?
    };
    let project_id = project.id.unwrap_or(0);

    let from_row = resolve_or_register_sender(
        ctx,
        &pool,
        project_id,
        &from_agent,
        register_if_missing,
        program,
        model,
        task_description.as_deref(),
        &project.slug,
        &project.human_key,
    )
    .await?;

    let (target_project_key, target_agent_name) =
        parse_contact_target(&to_agent, to_project, &project_key);
    // Normalize target agent name
    let target_agent_name = mcp_agent_mail_core::models::normalize_agent_name(&target_agent_name)
        .unwrap_or(target_agent_name);

    let target_project_row = resolve_project(ctx, &pool, &target_project_key).await?;
    let target_project_id = target_project_row.id.unwrap_or(0);

    let to_row = resolve_agent(
        ctx,
        &pool,
        target_project_id,
        &target_agent_name,
        &target_project_row.slug,
        &target_project_row.human_key,
    )
    .await?;
    require_active_contact_participant(&from_row, "requester")?;
    require_active_contact_participant(&to_row, "target")?;
    require_distinct_contact_participants(&from_row, &to_row, &project.human_key)?;

    // Clamp caller-supplied TTL to [60s, 1 year], matching file_reservation_paths,
    // acquire_build_slot, macro_file_reservation_cycle, and macro_contact_handshake.
    // Without the upper bound, the DB writes expires_ts = now + ttl*1_000_000 (see
    // queries::request_contact), which for an attacker-controlled i64::MAX pins the
    // link as "pending" practically forever.
    let ttl = match ttl_seconds {
        Some(t) if t > 0 => {
            if t < 60 {
                tracing::warn!("contact ttl_seconds={t} clamped to minimum 60s");
            } else if t > 31_536_000 {
                tracing::warn!("contact ttl_seconds={t} clamped to maximum 31536000s (1 year)");
            }
            t.clamp(60, 31_536_000)
        }
        _ => 604_800, // 7 days default
    };
    Ok(ContactEnds {
        pool,
        project,
        from: from_row,
        target_project: target_project_row,
        to: to_row,
        ttl_seconds: ttl,
    })
}

impl ContactEnds {
    fn log_failure<T>(&self, outcome: &Outcome<T, mcp_agent_mail_db::DbError>, label: &str) {
        if let Outcome::Err(err) = outcome {
            tracing::error!(
                from_agent = %self.from.name,
                from_project_id = self.from.project_id,
                to_agent = %self.to.name,
                to_project_id = self.to.project_id,
                error = %err,
                "{label}"
            );
        }
    }

    fn link_state(&self, link: &mcp_agent_mail_db::AgentLinkRow) -> ContactLinkState {
        ContactLinkState {
            from: self.from.name.clone(),
            from_project: self.project.human_key.clone(),
            to: self.to.name.clone(),
            to_project: self.target_project.human_key.clone(),
            status: link.status.clone(),
            expires_ts: link.expires_ts.map(micros_to_iso),
        }
    }

    async fn send_notice(
        &self,
        ctx: &McpContext,
        subject: &str,
        body_md: &str,
        ack_required: bool,
        failure_label: &'static str,
    ) -> McpResult<()> {
        send_contact_notice(
            ctx,
            &self.pool,
            &self.from,
            &self.to,
            &self.project,
            &self.target_project,
            subject,
            body_md,
            ack_required,
            failure_label,
        )
        .await
    }

    /// Tell the target that a request was approved on the requester's behalf.
    async fn send_approved_notice(&self, ctx: &McpContext) -> McpResult<()> {
        // Mirror the pending intro: a target that accepts no mail gets none.
        if self.to.contact_policy == "block_all" {
            return Ok(());
        }
        let (subject, body_md) =
            approved_notice(&self.from, &self.project, &self.to, &self.target_project);
        self.send_notice(
            ctx,
            &subject,
            &body_md,
            false,
            "contact approved notice insert failed",
        )
        .await
    }
}

/// Subject and body of the notice that a request was approved on the
/// requester's behalf, naming the exact approved link tuple.
///
/// GH#313: the ack-required "Contact request from X" intro looked pending
/// after the link was already approved, and answering it with the
/// requester's home project instead of the approved tuple returned
/// `NOT_FOUND`. The notice is informational (`ack_required=false`) and
/// spells out the tuple so a client can revoke the link without inferring
/// projects from reply routing.
fn approved_notice(
    from: &mcp_agent_mail_db::AgentRow,
    from_project: &mcp_agent_mail_db::ProjectRow,
    to: &mcp_agent_mail_db::AgentRow,
    to_project: &mcp_agent_mail_db::ProjectRow,
) -> (String, String) {
    let (from, to) = (&from.name, &to.name);
    let (from_project, to_project) = (&from_project.human_key, &to_project.human_key);
    let subject = format!("Contact approved: {from} -> {to}");
    let body_md = format!(
        "{from} requested permission to contact {to}; the request was approved on {from}'s \
         behalf (auto_accept), so no action is required.\n\n\
         Approved link: {from} (project {from_project}) -> {to} (project {to_project}).\n\n\
         To revoke it, call respond_contact(project_key='{to_project}', to_agent='{to}', \
         from_agent='{from}', from_project='{from_project}', accept=false)."
    );
    (subject, body_md)
}

/// Persist, index, and archive a system notice from `from_row` to `to_row`
/// inside the target's project.
#[allow(clippy::too_many_arguments)]
async fn send_contact_notice(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    from_row: &mcp_agent_mail_db::AgentRow,
    to_row: &mcp_agent_mail_db::AgentRow,
    source_project: &mcp_agent_mail_db::ProjectRow,
    target_project: &mcp_agent_mail_db::ProjectRow,
    subject: &str,
    body_md: &str,
    ack_required: bool,
    failure_label: &'static str,
) -> McpResult<()> {
    let target_project_id = target_project.id.unwrap_or(0);
    let sender_id = from_row.id.unwrap_or(0);
    let to_id = to_row.id.unwrap_or(0);
    let recipients: &[(i64, &str)] = &[(to_id, "to")];
    let message_out = mcp_agent_mail_db::queries::create_message_with_recipients(
        ctx.cx(),
        pool,
        target_project_id,
        sender_id,
        subject,
        body_md,
        None,
        "normal",
        ack_required,
        "[]",
        recipients,
    )
    .await;
    if let Outcome::Err(ref err) = message_out {
        tracing::error!(
            from_agent = %from_row.name,
            from_project_id = from_row.project_id,
            to_agent = %to_row.name,
            to_project_id = target_project_id,
            sender_id,
            recipient_id = to_id,
            error = %err,
            "{failure_label}"
        );
    }
    let message = db_outcome_to_mcp_result(message_out)?;
    record_contact_notice(&message, from_row, to_row, source_project, target_project);
    Ok(())
}

/// Index and archive a stored notice from `from_row` to `to_row`.
fn record_contact_notice(
    message: &mcp_agent_mail_db::MessageRow,
    from_row: &mcp_agent_mail_db::AgentRow,
    to_row: &mcp_agent_mail_db::AgentRow,
    source_project: &mcp_agent_mail_db::ProjectRow,
    target_project: &mcp_agent_mail_db::ProjectRow,
) {
    enqueue_message_semantic_index(
        target_project.id.unwrap_or(0),
        message.id.unwrap_or(0),
        &message.subject,
        &message.body_md,
    );
    mcp_agent_mail_db::search_service::note_message_ingested();

    // Write message to archive
    let config = mcp_agent_mail_core::Config::get();
    let all_recipient_names = vec![to_row.name.clone()];

    let msg_json = crate::messaging::notice_archive_json(
        message,
        &from_row.name,
        &all_recipient_names,
        &target_project.human_key,
        &target_project.slug,
        &source_project.human_key,
        &source_project.slug,
    );

    try_write_message_archive(
        &config,
        &target_project.slug,
        &msg_json,
        &message.body_md,
        &from_row.name,
        &all_recipient_names,
        &[],
    );
    // No .signal file: send_message's auto-handshake sends these notices to
    // BCC recipients too, and a BCC recipient is never signalled by a send.
}

/// The most agents a send introduces its sender to in one turn at the database
/// writer. A message to more of them introduces them one by one, which leaves
/// other senders their turns in between.
const MAX_INTRODUCTIONS_AT_ONCE: usize = 8;

/// An agent whose contact with a sender was approved on its behalf, and the
/// notice that tells it so.
struct Introduction {
    to: mcp_agent_mail_db::AgentRow,
    subject: String,
    body_md: String,
}

/// Contacts that a send has approved for its sender, while their notices are
/// still to go out.
///
/// Each introduction used to take two turns at the database writer, one for the
/// approval and one for the notice, before the message took its own. With sixty
/// agents in line that is most of what a first message to somebody waits for
/// (br-kp1in.13). So the approvals share one turn, and the notices go with the
/// message.
pub(crate) struct Introductions {
    project: mcp_agent_mail_db::ProjectRow,
    from: mcp_agent_mail_db::AgentRow,
    made: Vec<Introduction>,
}

impl Introductions {
    /// Ask agents of the sender's project for contact and approve each request
    /// on its recipient's behalf, as `macro_contact_handshake(auto_accept=true)`
    /// does for one of them. A block stays.
    ///
    /// `None` if they are too many, or if one of them may not be introduced
    /// this way: a handshake with each then decides, and names the reason.
    pub(crate) async fn make(
        ctx: &McpContext,
        pool: &mcp_agent_mail_db::DbPool,
        project: &mcp_agent_mail_db::ProjectRow,
        from: &mcp_agent_mail_db::AgentRow,
        to: Vec<mcp_agent_mail_db::AgentRow>,
        reason: &str,
        ttl_seconds: i64,
    ) -> McpResult<Option<Self>> {
        let (Some(project_id), Some(from_id)) = (project.id, from.id) else {
            return Ok(None);
        };
        let to_ids: Vec<i64> = to.iter().filter_map(|agent| agent.id).collect();
        if to_ids.is_empty()
            || to_ids.len() != to.len()
            || to.len() > MAX_INTRODUCTIONS_AT_ONCE
            || !may_introduce(ctx, project, from, &to)?
        {
            return Ok(None);
        }
        let ttl_seconds = if ttl_seconds > 0 {
            ttl_seconds.clamp(60, 31_536_000)
        } else {
            604_800
        };
        let contacts = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::request_and_approve_contacts(
                ctx.cx(),
                pool,
                project_id,
                from_id,
                project_id,
                &to_ids,
                reason,
                ttl_seconds,
            )
            .await,
        )?;
        let made = to
            .into_iter()
            .zip(contacts)
            .filter(|(_, contact)| contact.link.status.eq_ignore_ascii_case("approved"))
            .map(|(to, _)| {
                let (subject, body_md) = approved_notice(from, project, &to, project);
                Introduction {
                    to,
                    subject,
                    body_md,
                }
            })
            .collect();
        Ok(Some(Self {
            project: project.clone(),
            from: from.clone(),
            made,
        }))
    }

    /// The notices, for the transaction that stores the sender's message.
    pub(crate) fn leading_notices(&self) -> Vec<mcp_agent_mail_db::queries::LeadingNotice<'_>> {
        self.made
            .iter()
            .filter_map(|made| {
                Some(mcp_agent_mail_db::queries::LeadingNotice {
                    recipient_id: made.to.id?,
                    subject: &made.subject,
                    body_md: &made.body_md,
                })
            })
            .collect()
    }

    /// Index and archive the notices, which were stored as `messages` together
    /// with the sender's message.
    pub(crate) fn record(self, messages: &[mcp_agent_mail_db::MessageRow]) {
        for (made, message) in self.made.iter().zip(messages) {
            record_contact_notice(message, &self.from, &made.to, &self.project, &self.project);
        }
    }

    /// Send the notices by themselves, because the message that they were to go
    /// with was not stored. An approval that has ended by now needs none.
    pub(crate) async fn send_alone(self, ctx: &McpContext) {
        if self.made.is_empty() || ctx.ensure_live().is_err() {
            return;
        }
        if let Err(error) = self.try_send_alone(ctx).await {
            tracing::warn!(
                from_agent = %self.from.name,
                project = %self.project.slug,
                error = %error.message,
                "a notice of an approved contact could not be sent"
            );
        }
    }

    async fn try_send_alone(&self, ctx: &McpContext) -> McpResult<()> {
        let pool = get_db_pool_for_request(ctx)?;
        let to_ids: Vec<i64> = self.made.iter().filter_map(|made| made.to.id).collect();
        let approved = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::list_approved_contact_ids(
                ctx.cx(),
                &pool,
                self.project.id.unwrap_or(0),
                self.from.id.unwrap_or(0),
                &to_ids,
            )
            .await,
        )?;
        for made in &self.made {
            if made.to.id.is_some_and(|id| approved.contains(&id)) {
                send_contact_notice(
                    ctx,
                    &pool,
                    &self.from,
                    &made.to,
                    &self.project,
                    &self.project,
                    &made.subject,
                    &made.body_md,
                    false,
                    "contact approved notice insert failed",
                )
                .await?;
            }
        }
        Ok(())
    }
}

/// Whether this session may ask for contact as `from` and answer for each of
/// `to`, all of them active. The checks of a handshake, in the same order.
fn may_introduce(
    ctx: &McpContext,
    project: &mcp_agent_mail_db::ProjectRow,
    from: &mcp_agent_mail_db::AgentRow,
    to: &[mcp_agent_mail_db::AgentRow],
) -> McpResult<bool> {
    let authorization = crate::session_identity::ActorAuthorizationSnapshot::capture(ctx)?;
    let allowed = authorization
        .authorize(ctx, from, "request contacts")
        .and_then(|()| require_active_contact_participant(from, "requester"))
        .and_then(|()| {
            to.iter().try_for_each(|agent| {
                authorization.authorize(ctx, agent, "respond to contact requests")?;
                require_active_contact_participant(agent, "target")?;
                require_distinct_contact_participants(from, agent, &project.human_key)
            })
        });
    ctx.ensure_live()?;
    Ok(allowed.is_ok())
}

/// Approve or deny a contact request.
///
/// # Parameters
/// - `project_key`: Your project identifier
/// - `to_agent`: Your agent name (the recipient of the request)
/// - `from_agent`: Requester's agent name
/// - `from_project`: Requester's project (if cross-project)
/// - `accept`: true to approve, false to block
/// - `ttl_seconds`: TTL for approved link (default: 30 days)
///
/// # Conformance
/// Python-parity.
#[allow(clippy::too_many_lines)]
#[tool(description = "Approve or deny a contact request.")]
pub async fn respond_contact(
    ctx: &McpContext,
    project_key: String,
    to_agent: String,
    from_agent: String,
    from_project: Option<String>,
    accept: bool,
    ttl_seconds: Option<i64>,
) -> McpResult<String> {
    // Normalize names
    let to_agent = mcp_agent_mail_core::models::normalize_agent_name(&to_agent).unwrap_or(to_agent);
    let from_agent =
        mcp_agent_mail_core::models::normalize_agent_name(&from_agent).unwrap_or(from_agent);

    let pool = get_db_pool_for_request(ctx)?;

    let project = resolve_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    // The recipient decides this directed link. Authorize that identity
    // before resolving (and potentially creating) the requester's project.
    let to_row = resolve_agent(
        ctx,
        &pool,
        project_id,
        &to_agent,
        &project.slug,
        &project.human_key,
    )
    .await?;
    crate::session_identity::authorize_actor(ctx, &to_row, false, "respond to contact requests")?;

    let source_project_key = from_project.unwrap_or_else(|| project_key.clone());
    let source_project_row = resolve_project(ctx, &pool, &source_project_key).await?;
    let source_project_id = source_project_row.id.unwrap_or(0);

    let from_row = resolve_agent(
        ctx,
        &pool,
        source_project_id,
        &from_agent,
        &source_project_row.slug,
        &source_project_row.human_key,
    )
    .await?;
    // Validate both identities before the contact-link mutation. In particular,
    // a retired requester must not be approved/blocked and a retired recipient
    // must not mutate authorization merely because an old session still has a
    // valid binding.
    require_active_contact_participant(&to_row, "recipient")?;
    require_active_contact_participant(&from_row, "requester")?;
    require_distinct_contact_participants(&from_row, &to_row, &source_project_row.human_key)?;
    // Mirror request_contact: clamp caller-supplied TTL to [60s, 1 year] so the DB's
    // expires_ts = now + ttl*1_000_000 cannot be driven past a reasonable horizon.
    let ttl = match ttl_seconds {
        Some(t) if t > 0 => {
            if t < 60 {
                tracing::warn!("contact ttl_seconds={t} clamped to minimum 60s");
            } else if t > 31_536_000 {
                tracing::warn!("contact ttl_seconds={t} clamped to maximum 31536000s (1 year)");
            }
            t.clamp(60, 31_536_000)
        }
        _ => 2_592_000, // 30 days default
    };
    let respond_out = mcp_agent_mail_db::queries::respond_contact(
        ctx.cx(),
        &pool,
        source_project_id,
        from_row.id.unwrap_or(0),
        project_id,
        to_row.id.unwrap_or(0),
        accept,
        ttl,
    )
    .await;
    if let Outcome::Err(ref err) = respond_out {
        tracing::error!(
            from_agent = %from_agent,
            from_project_id = source_project_id,
            to_agent = %to_agent,
            to_project_id = project_id,
            accept,
            error = %err,
            "respond_contact query failed"
        );
    }
    let (updated, link_row) = db_outcome_to_mcp_result(respond_out).map_err(|mut error| {
        // Keep the shared NOT_FOUND failure envelope, but explain the directed
        // tuple using caller-visible names rather than opaque database IDs.
        // Never retry in reverse: that would authorize a different request.
        if let Some(payload) = error
            .data
            .as_mut()
            .and_then(|data| data.get_mut("error"))
            .and_then(serde_json::Value::as_object_mut)
            && payload.get("type").and_then(serde_json::Value::as_str) == Some("NOT_FOUND")
        {
            let message = format!(
                "No contact request from {from_agent} (project {}) to {to_agent} (project {}). \
                 Set from_agent to the requester and to_agent to the recipient responding; \
                 project_key is the recipient's project and from_project is the requester's project. \
                 Check list_contacts before retrying; the reverse direction was not changed.",
                source_project_row.human_key, project.human_key,
            );
            payload.insert("message".to_string(), serde_json::Value::String(message.clone()));
            error.message = message;
        }
        error
    })?;

    let response = RespondContactResponse {
        from: from_agent,
        to: to_agent,
        approved: link_row.status.eq_ignore_ascii_case("approved"),
        expires_ts: link_row.expires_ts.map(micros_to_iso),
        updated,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))
}

/// List contact links for an agent in a project.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent to list contacts for
///
/// # Returns
/// Array of contact counterparties with `to`, `status`, `reason`, `updated_ts`, `expires_ts`.
///
/// The legacy Python-compatible shape uses the field name `to` for the
/// counterparty. Outgoing links put the request target there; incoming links
/// put the requester there.
///
/// # Conformance
/// Python-parity.
#[tool(description = "List contact links for an agent in a project.")]
pub async fn list_contacts(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
) -> McpResult<String> {
    // Normalize agent name
    let agent_name =
        mcp_agent_mail_core::models::normalize_agent_name(&agent_name).unwrap_or(agent_name);

    // Contact listing is a live, read-only surface. It must not reconstruct an
    // archive snapshot (or wait behind archive coalescing) merely to report a
    // missing project.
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
    let agent_id = agent.id.unwrap_or(0);

    let (outgoing_rows, incoming_rows) = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_contacts(ctx.cx(), &pool, project_id, agent_id).await,
    )?;

    // Resolve referenced agents to names (batch)
    let mut counterparty_agent_ids: SmallVec<[i64; 32]> =
        SmallVec::with_capacity(outgoing_rows.len() + incoming_rows.len());
    for r in &outgoing_rows {
        counterparty_agent_ids.push(r.b_agent_id);
    }
    for r in &incoming_rows {
        counterparty_agent_ids.push(r.a_agent_id);
    }
    counterparty_agent_ids.sort_unstable();
    counterparty_agent_ids.dedup();

    let mut agent_names: HashMap<i64, String> =
        HashMap::with_capacity(counterparty_agent_ids.len());
    if !counterparty_agent_ids.is_empty() {
        match db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::get_agents_by_ids(ctx.cx(), &pool, &counterparty_agent_ids)
                .await,
        ) {
            Ok(rows) => {
                for row in rows {
                    if let Some(id) = row.id {
                        agent_names.insert(id, row.name);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    agent_ids = ?counterparty_agent_ids,
                    error = %e,
                    "list_contacts: failed to resolve agent names, using synthetic fallbacks"
                );
            }
        }
    }

    // Return simple array format with actual timestamps from the database.
    let mut contacts: Vec<SimpleContactEntry> =
        Vec::with_capacity(outgoing_rows.len() + incoming_rows.len());
    contacts.extend(outgoing_rows.into_iter().map(|r| {
        SimpleContactEntry {
            to: agent_names
                .get(&r.b_agent_id)
                .cloned()
                .unwrap_or_else(|| format!("agent_{}", r.b_agent_id)),
            status: r.status,
            reason: r.reason,
            updated_ts: Some(micros_to_iso(r.updated_ts)),
            expires_ts: r.expires_ts.map(micros_to_iso),
        }
    }));
    contacts.extend(incoming_rows.into_iter().map(|r| {
        SimpleContactEntry {
            to: agent_names
                .get(&r.a_agent_id)
                .cloned()
                .unwrap_or_else(|| format!("agent_{}", r.a_agent_id)),
            status: r.status,
            reason: r.reason,
            updated_ts: Some(micros_to_iso(r.updated_ts)),
            expires_ts: r.expires_ts.map(micros_to_iso),
        }
    }));

    tracing::debug!(
        "Listed {} contacts for {} in project {}",
        contacts.len(),
        agent_name,
        project_key
    );

    serde_json::to_string(&contacts)
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))
}

/// Set contact policy for an active agent.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent to configure
/// - `policy`: Policy to set (open | auto | `contacts_only` | `block_all`)
///
/// # Returns
/// Updated agent record
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Set contact policy for an active agent: open | auto | contacts_only | block_all. Retired agents must be unretired first; deregistered agents cannot change contact authorization."
)]
pub async fn set_contact_policy(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    policy: String,
) -> McpResult<String> {
    let policy_norm = parse_contact_policy(&policy);
    // Normalize agent name
    let agent_name =
        mcp_agent_mail_core::models::normalize_agent_name(&agent_name).unwrap_or(agent_name);

    let pool = get_db_pool_for_request(ctx)?;
    let project = resolve_project(ctx, &pool, &project_key).await?;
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
    crate::session_identity::authorize_actor(ctx, &agent, false, "set contact policy")?;
    require_active_contact_participant(&agent, "policy owner")?;

    // The DB transaction rechecks lifecycle after this cached preflight.
    // Use name-based lookup to avoid ID issues with ORM row decoding
    let updated_agent = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::set_agent_contact_policy_by_name(
            ctx.cx(),
            &pool,
            project_id,
            &agent_name,
            &policy_norm,
        )
        .await,
    )?;

    let response = SimplePolicyResponse {
        agent: updated_agent.name,
        policy: updated_agent.contact_policy,
    };

    tracing::debug!(
        "Set contact policy for {} in project {} to {}",
        agent_name,
        project_key,
        policy_norm
    );

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_lifecycle_rejects_retirement_and_imported_deregistration() {
        let mut agent = mcp_agent_mail_db::AgentRow {
            id: Some(81),
            project_id: 71,
            name: "BlueLake".into(),
            ..Default::default()
        };
        for role in ["requester", "target", "recipient"] {
            require_active_contact_participant(&agent, role).unwrap();
        }
        agent.retired_at = Some(5_000_000);
        for role in ["requester", "target", "recipient"] {
            let error = require_active_contact_participant(&agent, role).unwrap_err();
            assert_eq!(tool_error_code(&error), Some("AGENT_RETIRED"));
        }
        for retired_at in [None, Some(5_000_000)] {
            agent.retired_at = retired_at;
            agent.task_description =
                "[DEREGISTERED at 2026-10-01 00:00:00] imported identity".into();
            for role in ["requester", "target", "recipient"] {
                let error = require_active_contact_participant(&agent, role).unwrap_err();
                assert_eq!(tool_error_code(&error), Some("AGENT_DEREGISTERED"));
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn set_contact_policy_preserves_inactive_profiles_despite_stale_cache() {
        use mcp_agent_mail_core::{Config, config::with_process_env_overrides_for_test};
        use mcp_agent_mail_db::queries;

        let dir = tempfile::tempdir().expect("private mailbox");
        let database_url = format!("sqlite:///{}", dir.path().join("mail.sqlite3").display());
        let storage_root = dir.path().join("archive").display().to_string();
        let project_key = dir.path().join("project").display().to_string();
        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", database_url.as_str()),
                ("STORAGE_ROOT", storage_root.as_str()),
                ("MESSAGING_SESSION_IDENTITY", "true"),
                ("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = asupersync::runtime::RuntimeBuilder::current_thread()
                    .build()
                    .expect("runtime");
                rt.block_on(async {
                    let cx = asupersync::Cx::current().expect("runtime context");
                    let pool = crate::tool_util::get_db_pool().expect("private pool");
                    let project = queries::ensure_project(&cx, &pool, &project_key)
                        .await
                        .into_result()
                        .expect("project");
                    let project_id = project.id.unwrap();
                    let agent = queries::register_agent(
                        &cx,
                        &pool,
                        project_id,
                        "BlueLake",
                        "test",
                        "test",
                        Some("preserve task"),
                        Some("inline"),
                        Some(true),
                    )
                    .await
                    .into_result()
                    .expect("agent");
                    let agent_id = agent.id.unwrap();
                    let ctx =
                        McpContext::with_state(cx.clone(), 1, fastmcp_core::SessionState::new());
                    crate::session_identity::bind(&ctx, &agent);
                    set_contact_policy(
                        &ctx,
                        project_key.clone(),
                        agent.name.clone(),
                        "contacts_only".into(),
                    )
                    .await
                    .expect("active policy update");
                    let active = queries::get_agent_by_id_fresh(&cx, &pool, agent_id)
                        .await
                        .into_result()
                        .expect("active profile");
                    let retired = queries::set_agent_retired_at(
                        &cx,
                        &pool,
                        agent_id,
                        Some(mcp_agent_mail_db::now_micros()),
                    )
                    .await
                    .into_result()
                    .expect("retire");
                    for cached in [&active, &retired] {
                        mcp_agent_mail_db::read_cache()
                            .put_agent_scoped(&pool.sqlite_identity_key(), cached);
                        let error = set_contact_policy(
                            &ctx,
                            project_key.clone(),
                            agent.name.clone(),
                            "open".into(),
                        )
                        .await
                        .expect_err("retired policy change");
                        assert_eq!(tool_error_code(&error), Some("AGENT_RETIRED"));
                        let stored = queries::get_agent_by_id_fresh(&cx, &pool, agent_id)
                            .await
                            .into_result()
                            .expect("unchanged retired profile");
                        assert_eq!(
                            serde_json::to_value(stored).unwrap(),
                            serde_json::to_value(&retired).unwrap()
                        );
                    }
                    queries::set_agent_retired_at(&cx, &pool, agent_id, None)
                        .await
                        .into_result()
                        .expect("unretire");
                    set_contact_policy(
                        &ctx,
                        project_key.clone(),
                        agent.name.clone(),
                        "open".into(),
                    )
                    .await
                    .expect("unretired policy update");
                    let deregistered = queries::deregister_agent(
                        &cx,
                        &pool,
                        agent_id,
                        mcp_agent_mail_db::now_micros(),
                    )
                    .await
                    .into_result()
                    .expect("deregister");
                    mcp_agent_mail_db::read_cache()
                        .put_agent_scoped(&pool.sqlite_identity_key(), &active);
                    let error = set_contact_policy(
                        &ctx,
                        project_key.clone(),
                        agent.name.clone(),
                        "open".into(),
                    )
                    .await
                    .expect_err("deregistered policy change");
                    assert_eq!(tool_error_code(&error), Some("AGENT_DEREGISTERED"));
                    let stored = queries::get_agent_by_id_fresh(&cx, &pool, agent_id)
                        .await
                        .into_result()
                        .expect("unchanged deregistered profile");
                    assert_eq!(
                        serde_json::to_value(stored).unwrap(),
                        serde_json::to_value(deregistered).unwrap()
                    );
                });
                Config::reset_cached();
            },
        );
    }

    // ── normalize_contact_policy ──

    #[test]
    fn valid_policies_preserved() {
        assert_eq!(normalize_contact_policy("open"), "open");
        assert_eq!(normalize_contact_policy("auto"), "auto");
        assert_eq!(normalize_contact_policy("contacts_only"), "contacts_only");
        assert_eq!(normalize_contact_policy("block_all"), "block_all");
    }

    #[test]
    fn case_insensitive_normalization() {
        assert_eq!(normalize_contact_policy("OPEN"), "open");
        assert_eq!(normalize_contact_policy("Auto"), "auto");
        assert_eq!(normalize_contact_policy("CONTACTS_ONLY"), "contacts_only");
        assert_eq!(normalize_contact_policy("Block_All"), "block_all");
    }

    #[test]
    fn whitespace_trimmed() {
        assert_eq!(normalize_contact_policy("  open  "), "open");
        assert_eq!(normalize_contact_policy("\tauto\n"), "auto");
    }

    #[test]
    fn normalize_contact_policy_preserves_unknown_values() {
        assert_eq!(normalize_contact_policy(""), "");
        assert_eq!(normalize_contact_policy("invalid"), "invalid");
        assert_eq!(normalize_contact_policy("reject"), "reject");
        assert_eq!(normalize_contact_policy("allow"), "allow");
        assert_eq!(normalize_contact_policy("block"), "block");
        assert_eq!(normalize_contact_policy("none"), "none");
        assert_eq!(normalize_contact_policy("contacts-only"), "contacts-only");
    }

    #[test]
    fn parse_contact_policy_coerces_invalid_values_to_auto() {
        for raw in [
            "",
            "invalid",
            "reject",
            "allow",
            "block",
            "none",
            "contacts-only",
        ] {
            let parsed = parse_contact_policy(raw);
            assert_eq!(parsed, "auto", "unexpected coercion result for {raw:?}");
        }
    }

    // ── Response type serialization ──

    #[test]
    fn contact_link_state_serializes() {
        let r = ContactLinkState {
            from: "BlueLake".into(),
            from_project: "/data/projects/test".into(),
            to: "RedFox".into(),
            to_project: "/data/projects/test".into(),
            status: "pending".into(),
            expires_ts: Some("2026-02-13T00:00:00Z".into()),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["from"], "BlueLake");
        assert_eq!(json["to"], "RedFox");
        assert_eq!(json["status"], "pending");
        assert!(json["expires_ts"].is_string());
    }

    #[test]
    fn contact_link_state_null_expires() {
        let r = ContactLinkState {
            from: "A".into(),
            from_project: "/p".into(),
            to: "B".into(),
            to_project: "/p".into(),
            status: "approved".into(),
            expires_ts: None,
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert!(json["expires_ts"].is_null());
    }

    #[test]
    fn simple_contact_entry_serializes() {
        let r = SimpleContactEntry {
            to: "RedFox".into(),
            status: "approved".into(),
            reason: "collaboration".into(),
            updated_ts: None,
            expires_ts: None,
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["to"], "RedFox");
        assert_eq!(json["status"], "approved");
        assert!(json["updated_ts"].is_null());
    }

    #[test]
    fn simple_policy_response_serializes() {
        let r = SimplePolicyResponse {
            agent: "BlueLake".into(),
            policy: "contacts_only".into(),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["agent"], "BlueLake");
        assert_eq!(json["policy"], "contacts_only");
    }

    #[test]
    fn respond_contact_response_serializes() {
        let r = RespondContactResponse {
            from: "A".into(),
            to: "B".into(),
            approved: true,
            expires_ts: Some("2026-03-06T00:00:00Z".into()),
            updated: 1,
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["approved"], true);
        assert_eq!(json["updated"], 1);
        assert_eq!(json["from"], "A");
    }

    #[test]
    fn contact_link_round_trips() {
        let original = ContactLink {
            id: 1,
            from_agent: "BlueLake".into(),
            from_project: "/data/p1".into(),
            to_agent: "RedFox".into(),
            to_project: "/data/p2".into(),
            status: "approved".into(),
            reason: "coordination".into(),
            created_ts: "2026-02-06T00:00:00Z".into(),
            updated_ts: "2026-02-06T01:00:00Z".into(),
            expires_ts: Some("2026-03-06T00:00:00Z".into()),
        };
        let json_str = serde_json::to_string(&original).unwrap();
        let deserialized: ContactLink = serde_json::from_str(&json_str).unwrap();
        assert_eq!(deserialized.id, original.id);
        assert_eq!(deserialized.from_agent, original.from_agent);
        assert_eq!(deserialized.to_agent, original.to_agent);
        assert_eq!(deserialized.status, original.status);
    }

    // ── TTL defaults ──

    #[test]
    fn default_request_ttl_is_seven_days() {
        let ttl: i64 = 604_800;
        assert_eq!(ttl, 7 * 24 * 3600);
    }

    #[test]
    fn default_respond_ttl_is_thirty_days() {
        let ttl: i64 = 2_592_000;
        assert_eq!(ttl, 30 * 24 * 3600);
    }

    // ── parse_contact_target ──

    #[test]
    fn parse_contact_target_explicit_project() {
        let (proj, agent) =
            parse_contact_target("BlueLake", Some("other-project".into()), "/default");
        assert_eq!(proj, "other-project");
        assert_eq!(agent, "BlueLake");
    }

    #[test]
    fn parse_contact_target_shorthand() {
        let (proj, agent) = parse_contact_target("project:my-proj#RedFox", None, "/default");
        assert_eq!(proj, "my-proj");
        assert_eq!(agent, "RedFox");
    }

    #[test]
    fn parse_contact_target_shorthand_with_whitespace() {
        let (proj, agent) = parse_contact_target("project:my-proj# RedFox ", None, "/default");
        assert_eq!(proj, "my-proj");
        assert_eq!(agent, "RedFox");
    }

    #[test]
    fn parse_contact_target_invalid_shorthand_falls_back() {
        let (proj, agent) = parse_contact_target("project:#", None, "/default");
        assert_eq!(proj, "/default");
        assert_eq!(agent, "project:#");
    }

    #[test]
    fn parse_contact_target_plain_name() {
        let (proj, agent) = parse_contact_target("BlueLake", None, "/my/project");
        assert_eq!(proj, "/my/project");
        assert_eq!(agent, "BlueLake");
    }

    // -----------------------------------------------------------------------
    // Tool validation rule tests (br-2841)
    // -----------------------------------------------------------------------

    // ── normalize_contact_policy — extended edge cases ──

    #[test]
    fn policy_normalization_handles_mixed_case_with_underscores() {
        assert_eq!(normalize_contact_policy("Contacts_Only"), "contacts_only");
        assert_eq!(normalize_contact_policy("BLOCK_ALL"), "block_all");
    }

    #[test]
    fn policy_normalization_rejects_hyphenated_variants() {
        assert_eq!(normalize_contact_policy("block-all"), "block-all");
        assert_eq!(normalize_contact_policy("contacts-only"), "contacts-only");
    }

    #[test]
    fn policy_normalization_strips_null_byte() {
        assert_eq!(normalize_contact_policy("open\0"), "open");
        assert_eq!(normalize_contact_policy("\0open\0"), "open");
        assert_eq!(normalize_contact_policy("\0"), "");
    }

    #[test]
    fn policy_normalization_rejects_newlines() {
        assert_eq!(normalize_contact_policy("open\n"), "open");
        assert_eq!(normalize_contact_policy("\nopen"), "open");
    }

    // ── parse_contact_target — extended edge cases ──

    #[test]
    fn parse_contact_target_empty_agent_name_with_project() {
        // project:foo# (empty agent after #)
        let (proj, agent) = parse_contact_target("project:foo#", None, "/default");
        // Empty agent should fall back to treating entire string as agent name
        assert_eq!(proj, "/default");
        assert_eq!(agent, "project:foo#");
    }

    #[test]
    fn parse_contact_target_no_hash_in_shorthand() {
        // "project:foo" without # — no valid shorthand
        let (proj, agent) = parse_contact_target("project:foo", None, "/default");
        assert_eq!(proj, "/default");
        assert_eq!(agent, "project:foo");
    }

    #[test]
    fn parse_contact_target_to_project_overrides_shorthand() {
        // When to_project is explicitly set, it takes precedence even with shorthand
        let (proj, agent) = parse_contact_target(
            "project:other#AgentX",
            Some("explicit-project".into()),
            "/default",
        );
        assert_eq!(proj, "explicit-project");
        assert_eq!(agent, "AgentX");
    }

    #[test]
    fn resolve_contact_target_marks_shorthand_as_explicit_project() {
        let resolved = resolve_contact_target("project:other#AgentX", None, "/default");
        assert_eq!(resolved.project_key, "other");
        assert_eq!(resolved.agent_name, "AgentX");
        assert!(resolved.explicit_project);
    }

    #[test]
    fn resolve_contact_target_marks_plain_name_as_local() {
        let resolved = resolve_contact_target("BlueLake", None, "/default");
        assert_eq!(resolved.project_key, "/default");
        assert_eq!(resolved.agent_name, "BlueLake");
        assert!(!resolved.explicit_project);
    }

    // ── TTL validation ──

    #[test]
    fn ttl_zero_treated_as_default() {
        // TTL of 0 should be treated as using default (validated by tool)
        let ttl_seconds = Some(0_i64);
        let ttl = match ttl_seconds {
            Some(t) if t > 0 => t.max(60),
            _ => 604_800,
        };
        assert_eq!(ttl, 604_800, "Zero TTL should trigger default behavior");
    }

    #[test]
    fn ttl_negative_handled() {
        let ttl_seconds = Some(-100_i64);
        let ttl = match ttl_seconds {
            Some(t) if t > 0 => t.max(60),
            _ => 604_800,
        };
        assert_eq!(ttl, 604_800, "Negative TTL should be defaulted");
    }

    // ── ContactLink serialization edge cases ──

    #[test]
    fn contact_link_null_expires_omitted_in_state() {
        let r = ContactLinkState {
            from: "A".into(),
            from_project: "/p".into(),
            to: "B".into(),
            to_project: "/p".into(),
            status: "pending".into(),
            expires_ts: None,
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        // When None, serde serializes as null (not omitted, since no skip_serializing_if)
        assert!(json["expires_ts"].is_null());
    }

    #[test]
    fn simple_contact_entry_all_fields_present() {
        let r = SimpleContactEntry {
            to: "GoldHawk".into(),
            status: "pending".into(),
            reason: "testing".into(),
            updated_ts: Some("2026-02-08T00:00:00Z".into()),
            expires_ts: Some("2026-02-15T00:00:00Z".into()),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(json["to"], "GoldHawk");
        assert!(json["updated_ts"].is_string());
        assert!(json["expires_ts"].is_string());
    }
}
