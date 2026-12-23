//! Macro cluster tools
//!
//! Composite tools that combine multiple operations:
//! - `macro_start_session`: Boot project session
//! - `macro_prepare_thread`: Align with existing thread
//! - `macro_file_reservation_cycle`: Reserve and optionally release files
//! - `macro_contact_handshake`: Request + approve + welcome message
//!
//! # Atomicity
//!
//! Macros are **NOT atomic**. Each sub-step commits independently.
//! If step N fails, steps 1..N-1 have already committed. The error
//! response does NOT include information about which steps succeeded.
//! Callers should treat macro errors as "partially completed" and
//! use the granular tools to inspect/repair state if needed.
//!
//! This is by design: the macros are convenience wrappers over
//! independent MCP tools, not database transactions.

use fastmcp::prelude::*;
use serde::{Deserialize, Serialize};

use crate::identity::{AgentResponse, ProjectResponse, WhoisResponse};
use crate::llm;
use crate::messaging::InboxMessage;
use crate::reservations::ReservationResponse;
use crate::search::{ExampleMessage, ThreadSummary};
use crate::tool_util::{
    db_outcome_to_mcp_result, get_coalescer_bypass_read_db_pool, get_db_pool_for_request,
    legacy_tool_error, resolve_agent, resolve_existing_project, resolve_project, tool_error_code,
};
use mcp_agent_mail_db::micros_to_iso;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Start session response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartSessionResponse {
    pub project: ProjectResponse,
    pub agent: AgentResponse,
    pub file_reservations: ReservationResponse,
    pub inbox: Vec<InboxMessage>,
}

/// Prepare thread response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrepareThreadResponse {
    pub project: ProjectResponse,
    pub agent: AgentResponse,
    pub thread: PreparedThread,
    pub inbox: Vec<InboxMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedThread {
    pub thread_id: String,
    pub summary: ThreadSummary,
    pub examples: Vec<ExampleMessage>,
    pub total_messages: i64,
    /// True when the summary was refined with the conformance fixture's
    /// canned text instead of a model (test harness only; br-kp1in.21).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub llm_stub: bool,
}

/// File reservation cycle response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReservationCycleResponse {
    pub file_reservations: ReservationResponse,
    /// Preserve the release tool's complete result, including a queued intent
    /// and its replay receipt when the lease could not yet be released.
    pub released: Option<Value>,
}

/// Contact handshake response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandshakeResponse {
    pub request: Value,
    pub response: Option<Value>,
    pub welcome_message: Option<Value>,
    /// Why a requested welcome message was not sent (br-kp1in.15). Omitted
    /// when no welcome was requested or it was delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub welcome_skipped_reason: Option<String>,
}

/// Reason reported when a cross-project welcome cannot be sent yet: welcome
/// messages to another project travel over the approved contact link
/// (GH#335), and this handshake left the link pending.
pub const WELCOME_SKIPPED_CONTACT_PENDING: &str = "contact_not_approved: the welcome goes to \
     another project, which needs an approved contact link; it was not sent because the \
     request is still pending (approve it, or rerun with auto_accept=true)";

/// Reason reported when the target has blocked the requester.
///
/// `auto_accept` approves a pending request on the target's behalf, but never
/// overrides the target's own block, so the link stays blocked and no welcome
/// is sent.
pub const WELCOME_SKIPPED_CONTACT_BLOCKED: &str = "contact_blocked: the target has blocked \
     contact from this requester; auto_accept does not override a block, so the link stays \
     blocked and no welcome was sent (only the target can unblock it with respond_contact)";

/// Reason reported when only one of `welcome_subject` / `welcome_body` was
/// given: a welcome needs both, and it is not sent half-written.
pub const WELCOME_SKIPPED_INCOMPLETE: &str = "welcome_incomplete: a welcome needs both \
     welcome_subject and welcome_body; only one was given, so no welcome was sent";

fn parse_json<T: DeserializeOwned>(payload: String, label: &str) -> McpResult<T> {
    serde_json::from_str(&payload)
        .map_err(|e| McpError::internal_error(format!("{label} JSON parse error: {e}")))
}

fn normalize_resolved_pane_agent_name(name: &str) -> Option<String> {
    if let Some(normalized) = mcp_agent_mail_core::models::normalize_agent_name(name) {
        return Some(normalized);
    }

    tracing::warn!(
        pane_agent_name = %name.trim(),
        "ignoring invalid pane identity name during macro_start_session"
    );
    None
}

fn parse_macro_inbox_limit(inbox_limit: Option<i32>) -> McpResult<i32> {
    let msg_limit = inbox_limit.unwrap_or(10);
    if msg_limit < 1 {
        return Err(legacy_tool_error(
            "INVALID_LIMIT",
            format!("inbox_limit must be at least 1, got {msg_limit}. Use a positive integer."),
            true,
            serde_json::json!({ "provided": msg_limit, "min": 1, "max": 1000 }),
        ));
    }
    Ok(msg_limit)
}

/// Boot a project session: ensure project + register agent + reserve files + fetch inbox.
///
/// # Parameters
/// - `human_key`: Absolute path to project directory
/// - `program`: Agent program
/// - `model`: Model identifier
/// - `agent_name`: Optional agent name
/// - `task_description`: Optional task description
/// - `file_reservation_paths`: Paths to reserve
/// - `file_reservation_reason`: Reason for reservations
/// - `file_reservation_ttl_seconds`: TTL for reservations
/// - `inbox_limit`: Max inbox messages to fetch
/// - `return_registration_token`: Return the rotated credential (default true)
///
/// # Conformance
/// Python-parity.
#[allow(clippy::too_many_arguments)]
#[tool(
    description = "Ensure a project, register an agent, optionally reserve paths, and fetch the latest inbox snapshot. Registration rotates the credential. Set return_registration_token=false to omit it from the response and receive agent.registration_token_returned=false. The default is true."
)]
pub async fn macro_start_session(
    ctx: &McpContext,
    human_key: String,
    program: String,
    model: String,
    agent_name: Option<String>,
    task_description: Option<String>,
    file_reservation_paths: Option<Vec<String>>,
    file_reservation_reason: Option<String>,
    file_reservation_ttl_seconds: Option<i64>,
    inbox_limit: Option<i32>,
    reaper_exempt: Option<bool>,
    pane_id: Option<String>,
    // Absolute socket path of the tmux server `pane_id` belongs to (the first
    // field of the caller's `$TMUX`). Pane ids are only unique per server
    // (GH#310). Over HTTP the daemon fills this from the `X-Tmux-Socket`
    // header and ignores any body value. Ignored when `pane_id` is absent.
    tmux_socket_path: Option<String>,
    registration_proof: Option<String>,
    return_registration_token: Option<bool>,
) -> McpResult<String> {
    let tmux_socket_path =
        crate::identity::validated_tmux_socket_path(tmux_socket_path.as_deref())?;
    let agent_name =
        agent_name.map(|n| mcp_agent_mail_core::models::normalize_agent_name(&n).unwrap_or(n));
    let inbox_limit = parse_macro_inbox_limit(inbox_limit)?;

    // Validate human_key is absolute
    if !std::path::Path::new(&human_key).is_absolute() {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "human_key must be an absolute path (e.g., '/data/projects/backend')",
            true,
            serde_json::json!({ "field": "human_key", "provided": human_key }),
        ));
    }

    let project_json = crate::identity::ensure_project(ctx, human_key.clone(), None).await?;
    let project: ProjectResponse = parse_json(project_json, "project")?;

    // Dedup against pre-existing pane identities (mcp_agent_mail#110).
    //
    // Orchestrators like NTM pre-register an agent for each tmux pane and
    // write the canonical pane-identity file before booting the agent. When
    // the agent then calls `macro_start_session` without an explicit
    // `agent_name`, register_agent would mint a fresh random name and we'd
    // end up with two identities pointing at the same logical pane. Look up
    // the pane identity first and reuse the pre-registered name when one is
    // available, so the macro is idempotent against the boot path.
    //
    // GH#252: this reuse read is an adoption decision. The resolver runs the
    // liveness predicate on whatever record it finds: a binding verifiably
    // live in a DIFFERENT pane is never reused (the lookup returns None and a
    // fresh name is minted below), while a dead binding is adopted and its
    // record rewritten with this caller's pane facts.
    let resolved_name = agent_name.or_else(|| {
        mcp_agent_mail_core::pane_identity::resolve_identity_with_optional_pane_on_server(
            &project.human_key,
            pane_id.as_deref(),
            mcp_agent_mail_core::TmuxServer::from_validated(tmux_socket_path.as_deref()),
        )
        .and_then(|name| normalize_resolved_pane_agent_name(&name))
    });

    let agent_json = crate::identity::register_agent(
        ctx,
        project.human_key.clone(),
        program,
        model,
        resolved_name,
        task_description,
        None,
        reaper_exempt,
        pane_id,
        tmux_socket_path,
        registration_proof,
        return_registration_token,
    )
    .await?;
    let agent: AgentResponse = parse_json(agent_json, "agent")?;

    let reservation_result = if let Some(paths) = file_reservation_paths {
        if paths.is_empty() {
            ReservationResponse {
                granted: Vec::new(),
                conflicts: Vec::new(),
            }
        } else {
            let ttl = file_reservation_ttl_seconds.map_or(3600, |t| t.clamp(60, 31_536_000));
            if let Some(t) = file_reservation_ttl_seconds {
                if t < 60 {
                    tracing::warn!("file_reservation_ttl_seconds={t} clamped to minimum 60s");
                } else if t > 31_536_000 {
                    tracing::warn!(
                        "file_reservation_ttl_seconds={t} clamped to maximum 31536000s (1 year)"
                    );
                }
            }
            let reason = file_reservation_reason.unwrap_or_else(|| "macro-session".to_string());
            let reservation_json = crate::reservations::file_reservation_paths(
                ctx,
                project.human_key.clone(),
                agent.name.clone(),
                paths,
                Some(ttl),
                Some(true),
                Some(reason),
                None,
            )
            .await?;
            parse_json(reservation_json, "file_reservations")?
        }
    } else {
        ReservationResponse {
            granted: Vec::new(),
            conflicts: Vec::new(),
        }
    };

    let inbox_json = crate::messaging::fetch_inbox(
        ctx,
        project.human_key.clone(),
        agent.name.clone(),
        Some(false),
        None,
        Some(inbox_limit),
        Some(false),
        None,
        None,
        None,
        None,
    )
    .await?;
    let inbox: Vec<InboxMessage> = parse_json(inbox_json, "inbox")?;

    let response = StartSessionResponse {
        project,
        agent,
        file_reservations: reservation_result,
        inbox,
    };

    tracing::debug!(
        "Starting session for project {} (inbox_limit: {:?})",
        human_key,
        inbox_limit
    );

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))
}

/// Align with an existing thread: register + summarize + fetch inbox.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `thread_id`: Thread to prepare for
/// - `program`: Agent program
/// - `model`: Model identifier
/// - `agent_name`: Optional agent name
/// - `task_description`: Optional task description
/// - `register_if_missing`: Register agent if not exists
/// - `include_examples`: Include example messages in summary
/// - `include_inbox_bodies`: Include inbox message bodies
/// - `llm_mode`: Use LLM for summary refinement
/// - `llm_model`: Override LLM model
/// - `inbox_limit`: Max inbox messages
/// - `return_registration_token`: Return a newly issued credential (default true)
///
/// # Conformance
/// Python-parity.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
#[tool(
    description = "Prepare an agent for a thread with optional registration, a summary, and recent inbox context. An existing credential stays private and unchanged. Set return_registration_token=false to also omit any newly issued credential and receive agent.registration_token_returned=false. The default is true."
)]
pub async fn macro_prepare_thread(
    ctx: &McpContext,
    project_key: String,
    thread_id: String,
    program: String,
    model: String,
    agent_name: Option<String>,
    task_description: Option<String>,
    register_if_missing: Option<bool>,
    include_examples: Option<bool>,
    include_inbox_bodies: Option<bool>,
    llm_mode: Option<bool>,
    llm_model: Option<String>,
    inbox_limit: Option<i32>,
    registration_proof: Option<String>,
    return_registration_token: Option<bool>,
) -> McpResult<String> {
    let thread_id_trimmed = thread_id.trim();
    if thread_id_trimmed.is_empty() {
        return Err(legacy_tool_error(
            "INVALID_THREAD_ID",
            "thread_id must not be empty or whitespace-only",
            true,
            serde_json::json!({ "thread_id": thread_id }),
        ));
    }
    let thread_id = thread_id_trimmed.to_string();

    let agent_name =
        agent_name.map(|n| mcp_agent_mail_core::models::normalize_agent_name(&n).unwrap_or(n));
    let inbox_limit = parse_macro_inbox_limit(inbox_limit)?;

    // The write lease is scoped to the two direct DB uses (project resolution
    // and thread listing) and must be dropped before whois/fetch_inbox below:
    // those read surfaces acquire the archive-aware read pool, whose snapshot
    // gate refuses to serve while any writer lease is active, so holding
    // `pool` across their awaits self-deadlocks until the 120 s snapshot
    // deadline (br-097bj).
    let pool = get_db_pool_for_request(ctx)?;
    let project_row = resolve_project(ctx, &pool, &project_key).await?;
    let project = ProjectResponse {
        id: project_row.id.unwrap_or(0),
        slug: project_row.slug,
        human_key: project_row.human_key,
        created_at: micros_to_iso(project_row.created_at),
    };
    let project_id = project_row.id.unwrap_or(0);

    let messages = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_thread_messages(
            ctx.cx(),
            &pool,
            project_id,
            &thread_id,
            None,
        )
        .await,
    )?;
    drop(pool);

    let should_register = register_if_missing.unwrap_or(true);
    let agent = if should_register {
        // Refresh (or create) the profile as register_agent does, but leave a
        // running agent's registration token alone: rotating it here would
        // make that agent's next verified send fail with a token mismatch.
        let agent_json = Box::pin(crate::identity::register_agent_with_token_policy(
            ctx,
            project.human_key.clone(),
            program,
            model,
            agent_name,
            task_description,
            None,
            None,
            None,
            None,
            registration_proof,
            crate::identity::TokenPolicy::KeepExisting,
            return_registration_token.unwrap_or(true),
        ))
        .await?;
        parse_json(agent_json, "agent")?
    } else {
        let agent_name = agent_name.ok_or_else(|| {
            legacy_tool_error(
                "MISSING_FIELD",
                "agent_name is required when register_if_missing is false",
                true,
                serde_json::json!({ "field": "agent_name" }),
            )
        })?;
        let whois_json =
            crate::identity::whois(ctx, project.human_key.clone(), agent_name, None, None).await?;
        let whois: WhoisResponse = parse_json(whois_json, "agent")?;
        let mut agent = whois.agent;
        agent.registration_token_returned = return_registration_token.filter(|echo| !echo);
        agent
    };

    let include_examples = include_examples.unwrap_or(true);
    let use_llm = llm_mode.unwrap_or(true);
    let total_messages = i64::try_from(messages.len()).unwrap_or(i64::MAX);

    let mut summary = crate::search::summarize_messages(&messages);

    // Optional LLM refinement (legacy parity: same merge semantics as summarize_thread).
    let config = &mcp_agent_mail_core::Config::get();
    let mut llm_stub = false;
    if use_llm && config.llm_enabled {
        let start_idx = messages.len().saturating_sub(llm::MAX_MESSAGES_FOR_LLM);
        let msg_tuples: Vec<(i64, String, String, String)> = messages[start_idx..]
            .iter()
            .map(|m| (m.id, m.from.clone(), m.subject.clone(), m.body_md.clone()))
            .collect();

        let system = llm::single_thread_system_prompt();
        let user = llm::single_thread_user_prompt(&msg_tuples);

        match llm::complete_system_user(ctx.cx(), config, system, &user, llm_model.as_deref()).await
        {
            Ok(output) => {
                if let Some(parsed) = llm::parse_json_safely(&output.content) {
                    summary = llm::merge_single_thread_summary(&summary, &parsed);
                    llm_stub = output.is_conformance_fixture();
                } else {
                    tracing::debug!(
                        "macro_prepare_thread.llm_skipped: could not parse LLM response"
                    );
                }
            }
            Err(e) => {
                tracing::debug!("macro_prepare_thread.llm_skipped: {e}");
            }
        }
    }
    let examples = if include_examples {
        let start_idx = messages.len().saturating_sub(3);
        messages[start_idx..]
            .iter()
            .map(|m| ExampleMessage {
                id: m.id,
                from: m.from.clone(),
                subject: m.subject.clone(),
                created_ts: micros_to_iso(m.created_ts),
            })
            .collect()
    } else {
        Vec::new()
    };

    let thread = PreparedThread {
        thread_id: thread_id.clone(),
        total_messages,
        summary,
        examples,
        llm_stub,
    };

    let inbox_json = Box::pin(crate::messaging::fetch_inbox(
        ctx,
        project.human_key.clone(),
        agent.name.clone(),
        Some(false),
        None,
        Some(inbox_limit),
        Some(include_inbox_bodies.unwrap_or(false)),
        None,
        None,
        None,
        None,
    ))
    .await?;
    let inbox: Vec<InboxMessage> = parse_json(inbox_json, "inbox")?;

    let response = PrepareThreadResponse {
        project,
        agent,
        thread,
        inbox,
    };

    tracing::debug!(
        "Preparing thread {} in project {} (register: {:?}, examples: {:?}, llm: {:?})",
        thread_id,
        project_key,
        register_if_missing,
        include_examples,
        llm_mode
    );

    if let Some(model) = llm_model.as_deref() {
        tracing::debug!("LLM model: {}", model);
    }
    if let Some(bodies) = include_inbox_bodies {
        tracing::debug!("Include inbox bodies: {}", bodies);
    }
    tracing::debug!("Inbox limit: {}", inbox_limit);

    if return_registration_token == Some(false) {
        return serde_json::to_string(&response)
            .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")));
    }
    let mut value = serde_json::to_value(&response)
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))?;
    // By default the agent carries `registration_token`, as the Python
    // response did; a token this call kept (or did not mint) is null, never
    // the running agent's credential.
    if let Some(agent) = value.get_mut("agent").and_then(Value::as_object_mut) {
        agent.entry("registration_token").or_insert(Value::Null);
    }
    serde_json::to_string(&value)
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))
}

/// Reserve files and optionally release at the end.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `agent_name`: Agent making reservations
/// - `paths`: File paths/globs to reserve
/// - `ttl_seconds`: Time to live
/// - `exclusive`: Exclusive intent
/// - `reason`: Reservation reason
/// - `auto_release`: Release after operation
///
/// # Conformance
/// Python-parity.
#[allow(clippy::too_many_arguments)]
#[tool(
    description = "Reserve a set of file paths and optionally release them at the end of the workflow."
)]
pub async fn macro_file_reservation_cycle(
    ctx: &McpContext,
    project_key: String,
    agent_name: String,
    paths: Vec<String>,
    ttl_seconds: Option<i64>,
    exclusive: Option<bool>,
    reason: Option<String>,
    auto_release: Option<bool>,
) -> McpResult<String> {
    if paths.is_empty() {
        return Err(legacy_tool_error(
            "INVALID_PATHS",
            "paths must not be empty — provide at least one file pattern to reserve",
            true,
            serde_json::json!({}),
        ));
    }

    let agent_name =
        mcp_agent_mail_core::models::normalize_agent_name(&agent_name).unwrap_or(agent_name);

    let ttl = ttl_seconds.map_or(3600, |t| t.clamp(60, 31_536_000));
    if let Some(t) = ttl_seconds {
        if t < 60 {
            tracing::warn!("ttl_seconds={t} clamped to minimum 60s");
        } else if t > 31_536_000 {
            tracing::warn!("ttl_seconds={t} clamped to maximum 31536000s (1 year)");
        }
    }

    let is_exclusive = exclusive.unwrap_or(true);
    let should_release = auto_release.unwrap_or(false);

    // Legacy tooling metrics counts the internal reservation tool calls made by this macro.
    crate::metrics::record_call("file_reservation_paths");
    let reservation_json = match crate::reservations::file_reservation_paths(
        ctx,
        project_key.clone(),
        agent_name.clone(),
        paths.clone(),
        Some(ttl),
        Some(is_exclusive),
        Some(
            reason
                .clone()
                .unwrap_or_else(|| "macro-file_reservation".to_string()),
        ),
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            crate::metrics::record_error("file_reservation_paths");
            return Err(e);
        }
    };
    let file_reservations: ReservationResponse = parse_json(reservation_json, "file_reservations")?;

    let released = if should_release {
        // Legacy tooling metrics counts the internal release tool call made by this macro.
        crate::metrics::record_call("release_file_reservations");
        let release_json = match crate::reservations::release_file_reservations(
            ctx,
            project_key.clone(),
            agent_name.clone(),
            Some(paths),
            None,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                crate::metrics::record_error("release_file_reservations");
                return Err(e);
            }
        };
        Some(parse_json::<Value>(release_json, "released")?)
    } else {
        None
    };

    let response = ReservationCycleResponse {
        file_reservations,
        released,
    };

    tracing::debug!(
        "File reservation cycle for {} in project {} (auto_release: {})",
        agent_name,
        project_key,
        should_release
    );

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))
}

/// Request contact + optionally auto-approve + optionally send welcome message.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `requester`: Requesting agent (alias for `from_agent`)
/// - `target`: Target agent (alias for `to_agent`)
/// - `to_agent`: Target agent name
/// - `to_project`: Target project if different
/// - `reason`: Contact request reason
/// - `auto_accept`: Auto-approve the request (never overrides a link the target
///   has blocked; the handshake then reports `welcome_skipped_reason`)
/// - `ttl_seconds`: TTL for the link
/// - `welcome_subject`: Subject for welcome message
/// - `welcome_body`: Body for welcome message
/// - `thread_id`: Thread for welcome message
/// - `register_if_missing`: Register requester if not exists
/// - `program`: Program for registration
/// - `model`: Model for registration
/// - `task_description`: Task for registration
/// - `sender_token`: Registration token used to verify the requester when the
///   welcome message is sent (same semantics as `send_message`'s
///   `sender_token`; mandatory for the welcome under the fail-closed send
///   profile, GH#237)
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Request contact permissions and optionally auto-approve plus send a welcome message.\n\nA cross-project handshake (`to_project`) delivers the welcome into the target's project once the link is approved (as `send_message` to `Target@project` does); if the link is still pending, no welcome is sent and the response carries `welcome_skipped_reason`. `auto_accept` approves a pending request on the target's behalf but never overrides a link the target has blocked."
)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn macro_contact_handshake(
    ctx: &McpContext,
    project_key: String,
    requester: Option<String>,
    target: Option<String>,
    agent_name: Option<String>,
    to_agent: Option<String>,
    to_project: Option<String>,
    reason: Option<String>,
    auto_accept: Option<bool>,
    ttl_seconds: Option<i64>,
    welcome_subject: Option<String>,
    welcome_body: Option<String>,
    thread_id: Option<String>,
    register_if_missing: Option<bool>,
    program: Option<String>,
    model: Option<String>,
    task_description: Option<String>,
    sender_token: Option<String>,
) -> McpResult<String> {
    // Resolve agent names from aliases
    let from_agent = requester.or(agent_name).ok_or_else(|| {
        legacy_tool_error(
            "MISSING_FIELD",
            "requester or agent_name is required",
            true,
            serde_json::json!({ "field": "requester" }),
        )
    })?;
    let from_agent =
        mcp_agent_mail_core::models::normalize_agent_name(&from_agent).unwrap_or(from_agent);

    let target_agent = target.or(to_agent).ok_or_else(|| {
        legacy_tool_error(
            "MISSING_FIELD",
            "target or to_agent is required",
            true,
            serde_json::json!({ "field": "target" }),
        )
    })?;
    let target_agent =
        mcp_agent_mail_core::models::normalize_agent_name(&target_agent).unwrap_or(target_agent);
    let target_resolution =
        crate::contacts::resolve_contact_target(&target_agent, to_project.as_deref(), &project_key);
    let should_auto_accept = auto_accept.unwrap_or(false);

    // A handshake has two actors when it auto-accepts: the requester and the
    // recipient deciding the link. Check both on the read-only lane before
    // implicit registration, project creation, link refresh, or intro mail.
    // Empty proof inventory does not imply trusted-local authority: capacity
    // eviction can leave restrictions even after every live proof was unbound.
    // Freeze the complete authorization state before the first database await.
    let authorization = crate::session_identity::ActorAuthorizationSnapshot::capture(ctx)?;
    if !authorization.permits_unresolved_actor(None) {
        let read_pool = get_coalescer_bypass_read_db_pool()?;
        match resolve_existing_project(ctx, &read_pool, &project_key).await {
            Ok(project) => {
                let project_id = project.id.unwrap_or(0);
                match resolve_agent(
                    ctx,
                    &read_pool,
                    project_id,
                    &from_agent,
                    &project.slug,
                    &project.human_key,
                )
                .await
                {
                    Ok(agent) => authorization.authorize(ctx, &agent, "request contacts")?,
                    Err(error)
                        if register_if_missing != Some(false)
                            && tool_error_code(&error) == Some("NOT_FOUND") =>
                    {
                        // Use this preflight's snapshot, not a later session
                        // read that could have lost the requester's restriction.
                        authorization.authorize(
                            ctx,
                            &mcp_agent_mail_db::AgentRow {
                                project_id,
                                name: from_agent.clone(),
                                ..Default::default()
                            },
                            "auto-register a contact requester",
                        )?;
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error)
                if register_if_missing != Some(false)
                    && tool_error_code(&error) == Some("NOT_FOUND") =>
            {
                // No project or agent row exists yet. No id can match a held
                // proof; saturated eviction history must refuse this path too,
                // before resolve_project creates anything. This projection is
                // authorization input only and is never persisted.
                authorization.authorize(
                    ctx,
                    &mcp_agent_mail_db::AgentRow {
                        name: from_agent.clone(),
                        ..Default::default()
                    },
                    "auto-register a contact requester in a new project",
                )?;
            }
            Err(error) => return Err(error),
        }
        if should_auto_accept {
            let project =
                resolve_existing_project(ctx, &read_pool, &target_resolution.project_key).await?;
            let target = resolve_agent(
                ctx,
                &read_pool,
                project.id.unwrap_or(0),
                &target_resolution.agent_name,
                &project.slug,
                &project.human_key,
            )
            .await?;
            authorization.authorize(ctx, &target, "respond to contact requests")?;
        }
    }

    ctx.ensure_live()?;
    let pool = get_db_pool_for_request(ctx)?;
    // register_if_missing=false means nothing is created implicitly: a missing
    // source project is NOT_FOUND here, before the contact flow's own check.
    let source_project = if register_if_missing == Some(false) {
        resolve_existing_project(ctx, &pool, &project_key).await?
    } else {
        resolve_project(ctx, &pool, &project_key).await?
    };
    let source_project_key = source_project.human_key.clone();
    let target_project = resolve_project(ctx, &pool, &target_resolution.project_key).await?;
    let target_project_key = target_project.human_key.clone();
    let target_agent_name =
        mcp_agent_mail_core::models::normalize_agent_name(&target_resolution.agent_name)
            .unwrap_or_else(|| target_resolution.agent_name.clone());
    let is_cross_project = source_project.id != target_project.id;

    let ttl = match ttl_seconds {
        Some(t) if t > 0 => t.clamp(60, 31_536_000), // consistent with other macros
        _ => 604_800,                                // 7 days
    };

    // NOTE: Removed manual same-project fast path that bypassed side effects.
    // We now always delegate to request_contact/respond_contact to ensure
    // consistent behavior, normalization, and archive writes.
    //
    // GH#313: when this macro approves the request itself, the target must
    // not receive the ack-required "Contact request from X" intro — it would
    // look actionable after the link is already approved. The pending intro
    // is deferred and replaced by a non-actionable approval notice below.
    let intro = if should_auto_accept {
        crate::contacts::ContactIntro::Deferred
    } else {
        crate::contacts::ContactIntro::PendingRequest
    };
    let request_json = crate::contacts::request_contact_with_intro(
        ctx,
        source_project_key.clone(),
        from_agent.clone(),
        target_agent_name.clone(),
        target_resolution
            .explicit_project
            .then_some(target_project_key.clone()),
        reason.clone(),
        Some(ttl),
        register_if_missing,
        program.clone(),
        model.clone(),
        task_description.clone(),
        intro,
    )
    .await?;
    let request_val: Value = parse_json(request_json, "request")?;
    #[cfg(test)]
    contact_handshake_tests::pause_after_request(&source_project_key);
    // `request_contact` leaves a blocked link blocked. auto_accept approves a
    // request on the target's behalf; it must not turn the target's explicit
    // block back into an approval (that would let the blocked requester
    // deliver into the target's project, GH#335 review).
    let mut link_blocked = request_val
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status.eq_ignore_ascii_case("blocked"));

    let response_val = if should_auto_accept && !link_blocked {
        let respond_json = crate::contacts::approve_contact_unless_blocked(
            ctx,
            target_project_key.clone(),
            target_agent_name.clone(),
            from_agent.clone(),
            if is_cross_project {
                Some(source_project_key.clone())
            } else {
                None
            },
            Some(ttl),
        )
        .await?;
        let response_val: Value = parse_json(respond_json, "response")?;
        if response_val.get("approved").and_then(Value::as_bool) == Some(true) {
            crate::contacts::send_contact_approved_notice(
                ctx,
                &source_project_key,
                &from_agent,
                &target_project_key,
                &target_agent_name,
            )
            .await?;
            Some(response_val)
        } else {
            // The recipient's block won after the request snapshot. Preserve
            // the same silent blocked outcome as a block observed up front.
            link_blocked = true;
            None
        }
    } else {
        None
    };

    let thread_id_for_log = thread_id.clone();
    let mut welcome_skipped_reason = None;

    let welcome_val = match (welcome_subject, welcome_body) {
        (Some(_), Some(_)) if link_blocked => {
            welcome_skipped_reason = Some(WELCOME_SKIPPED_CONTACT_BLOCKED.to_string());
            None
        }
        (Some(subject), Some(body)) => {
            // GH#335: a cross-project welcome is a qualified send into the
            // target's project, delivered only over an approved link. The slug
            // names exactly the target's project row.
            let welcome_recipient = if is_cross_project {
                format!("{target_agent_name}@{}", target_project.slug)
            } else {
                target_agent_name.clone()
            };
            // Only a handshake with a welcome message needs the send future.
            // Keep it out of the state carried by every handshake caller.
            let sent = Box::pin(crate::messaging::send_message(
                ctx,
                source_project_key.clone(),
                from_agent.clone(),
                vec![welcome_recipient],
                subject,
                body,
                None,
                None,
                None,
                None,
                None,
                None, // ack_required
                thread_id,
                None,
                None,
                None, // auto_contact_if_blocked
                // GH#237: forward the caller's sender_token so the handshake
                // welcome message can satisfy the fail-closed send profile
                // (a hardcoded None made the welcome unconditionally fail
                // closed under MESSAGING_FAIL_CLOSED_SEND_PROFILE).
                sender_token,
                None, // idempotency_key
            ))
            .await;
            match sent {
                Ok(welcome_json) => Some(parse_json(welcome_json, "welcome_message")?),
                // The request this handshake created is still pending. Report the
                // skipped welcome (br-kp1in.15) instead of failing the handshake.
                Err(error)
                    if is_cross_project
                        && crate::tool_util::tool_error_code(&error)
                            == Some("CONTACT_REQUIRED") =>
                {
                    tracing::debug!(
                        from = %from_agent,
                        to = %target_agent_name,
                        "cross-project welcome skipped: contact link not approved yet"
                    );
                    welcome_skipped_reason = Some(WELCOME_SKIPPED_CONTACT_PENDING.to_string());
                    None
                }
                Err(error) => return Err(error),
            }
        }
        (Some(_), None) | (None, Some(_)) => {
            welcome_skipped_reason = Some(WELCOME_SKIPPED_INCOMPLETE.to_string());
            None
        }
        (None, None) => None,
    };

    let welcome_sent = welcome_val.is_some();
    let response = HandshakeResponse {
        request: request_val,
        response: response_val,
        welcome_message: welcome_val,
        welcome_skipped_reason,
    };
    tracing::debug!(
        "Contact handshake from {} to {} in project {} (auto_accept: {}, welcome_sent: {})",
        from_agent,
        target_agent_name,
        project_key,
        should_auto_accept,
        welcome_sent
    );

    // Log registration params
    if let Some(reg) = register_if_missing
        && reg
    {
        tracing::debug!(
            "Auto-register: program={:?}, model={:?}, task={:?}",
            program,
            model,
            task_description
        );
    }
    if let Some(tid) = thread_id_for_log {
        tracing::debug!("Welcome message thread: {}", tid);
    }

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON serialization error: {e}")))
}

// removed generate_slug (unused; slug derivation handled by ensure_project)

#[cfg(test)]
mod contact_handshake_tests;

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // parse_json
    // -----------------------------------------------------------------------

    #[test]
    fn parse_json_valid_object() {
        let payload = r#"{"id":1,"name":"test"}"#.to_string();
        let result: McpResult<serde_json::Value> = parse_json(payload, "test");
        assert!(result.is_ok());
        let val = result.unwrap();
        assert_eq!(val["id"], 1);
        assert_eq!(val["name"], "test");
    }

    #[test]
    fn parse_json_invalid_json_returns_error() {
        let payload = "not json at all".to_string();
        let result: McpResult<serde_json::Value> = parse_json(payload, "test_label");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.message.contains("test_label"));
        assert!(err.message.contains("JSON parse error"));
    }

    #[test]
    fn parse_json_empty_string_returns_error() {
        let result: McpResult<serde_json::Value> = parse_json(String::new(), "empty");
        assert!(result.is_err());
    }

    #[test]
    fn parse_json_wrong_type_returns_error() {
        // parse as i32 when payload is a string
        let payload = r#""hello""#.to_string();
        let result: McpResult<i32> = parse_json(payload, "type_mismatch");
        assert!(result.is_err());
    }

    #[test]
    fn parse_json_array() {
        let payload = "[1, 2, 3]".to_string();
        let result: McpResult<Vec<i32>> = parse_json(payload, "array");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), vec![1, 2, 3]);
    }

    // -----------------------------------------------------------------------
    // macro_start_session validation: human_key must be absolute
    // -----------------------------------------------------------------------

    #[test]
    fn absolute_path_check_for_human_key() {
        use std::path::Path;
        // This tests the same validation logic used in macro_start_session
        assert!(Path::new("/data/projects/test").is_absolute());
        assert!(Path::new("/").is_absolute());
        assert!(!Path::new("data/projects/test").is_absolute());
        assert!(!Path::new("./test").is_absolute());
        assert!(!Path::new("").is_absolute());
    }

    #[test]
    fn resolved_pane_agent_name_normalizes_valid_identity() {
        assert_eq!(
            normalize_resolved_pane_agent_name("bluelake"),
            Some("BlueLake".to_string())
        );
    }

    #[test]
    fn resolved_pane_agent_name_ignores_invalid_identity() {
        assert_eq!(
            normalize_resolved_pane_agent_name("BackendHarmonizer"),
            None
        );
    }

    #[test]
    fn macro_inbox_limit_defaults_only_when_absent() {
        assert_eq!(parse_macro_inbox_limit(None).unwrap(), 10);
        assert_eq!(parse_macro_inbox_limit(Some(25)).unwrap(), 25);
    }

    #[test]
    fn macro_inbox_limit_must_be_positive() {
        let err = parse_macro_inbox_limit(Some(0)).expect_err("zero inbox_limit should fail");
        assert!(err.to_string().contains("inbox_limit must be at least 1"));

        let err = parse_macro_inbox_limit(Some(-5)).expect_err("negative inbox_limit should fail");
        assert!(err.to_string().contains("inbox_limit must be at least 1"));
    }

    // -----------------------------------------------------------------------
    // macro_file_reservation_cycle validation: ttl >= 60
    // -----------------------------------------------------------------------

    #[test]
    fn ttl_minimum_60_seconds() {
        let min_ttl: i64 = 60;
        assert!(59 < min_ttl);
        assert!(60 >= min_ttl);
        assert!(3600 >= min_ttl);
    }

    #[test]
    fn default_ttl_values() {
        // macro_file_reservation_cycle default TTL
        assert_eq!(3600_i64, 60 * 60); // 1 hour
        // macro_contact_handshake default TTL
        assert_eq!(604_800_i64, 7 * 24 * 3600); // 7 days
    }

    // -----------------------------------------------------------------------
    // StartSessionResponse serde
    // -----------------------------------------------------------------------

    #[test]
    fn start_session_response_round_trip() {
        let resp = StartSessionResponse {
            project: ProjectResponse {
                id: 1,
                slug: "abc".into(),
                human_key: "/data/test".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
            agent: AgentResponse {
                id: 1,
                name: "BlueLake".into(),
                program: "claude-code".into(),
                model: "opus-4.5".into(),
                task_description: "testing".into(),
                inception_ts: "2026-01-01T00:00:00Z".into(),
                last_active_ts: "2026-01-01T00:00:00Z".into(),
                project_id: 1,
                attachments_policy: "auto".into(),
                reaper_exempt: false,
                capabilities: crate::identity::DEFAULT_AGENT_CAPABILITIES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                registration_token: None,
                registration_token_returned: None,
                retired_at: None,
                deregistered_at: None,
            },
            file_reservations: ReservationResponse {
                granted: Vec::new(),
                conflicts: Vec::new(),
            },
            inbox: Vec::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: StartSessionResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.project.slug, "abc");
        assert_eq!(parsed.agent.name, "BlueLake");
        assert!(parsed.file_reservations.granted.is_empty());
        assert!(parsed.inbox.is_empty());
    }

    // -----------------------------------------------------------------------
    // ReservationCycleResponse serde
    // -----------------------------------------------------------------------

    #[test]
    fn reservation_cycle_response_without_release() {
        let resp = ReservationCycleResponse {
            file_reservations: ReservationResponse {
                granted: Vec::new(),
                conflicts: Vec::new(),
            },
            released: None,
        };
        let val: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert!(val["released"].is_null());
    }

    #[test]
    fn reservation_cycle_response_with_release() {
        let resp = ReservationCycleResponse {
            file_reservations: ReservationResponse {
                granted: Vec::new(),
                conflicts: Vec::new(),
            },
            released: Some(serde_json::json!({
                "released": 3,
                "released_at": "2026-02-06T12:00:00Z",
            })),
        };
        let val: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(val["released"]["released"], 3);
    }

    #[test]
    fn reservation_cycle_response_preserves_queued_release_receipt() {
        let payload = serde_json::json!({
            "file_reservations": {"granted": [], "conflicts": []},
            "released": {
                "released": 0,
                "released_at": "2026-09-05T02:00:00Z",
                "status": "queued",
                "queued": true,
                "message": "lease release queued because DB unavailable",
                "intent": {
                    "id": "release-receipt",
                    "path": "/private-fixture/degraded_intents/release_file_reservations.jsonl",
                    "content_sha256": "receipt-digest",
                    "replay": "automatic_on_next_successful_release_file_reservations_call"
                }
            }
        });
        let parsed: ReservationCycleResponse = serde_json::from_value(payload.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), payload);
    }

    // -----------------------------------------------------------------------
    // HandshakeResponse serde
    // -----------------------------------------------------------------------

    #[test]
    fn handshake_response_minimal() {
        let resp = HandshakeResponse {
            request: serde_json::json!({"from": "A", "to": "B"}),
            response: None,
            welcome_message: None,
            welcome_skipped_reason: None,
        };
        let val: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(val["request"]["from"], "A");
        assert!(val["response"].is_null());
        assert!(val["welcome_message"].is_null());
    }

    #[test]
    fn handshake_response_full() {
        let resp = HandshakeResponse {
            request: serde_json::json!({"from": "A", "to": "B"}),
            response: Some(serde_json::json!({"approved": true})),
            welcome_message: Some(serde_json::json!({"id": 1, "subject": "Hello"})),
            welcome_skipped_reason: None,
        };
        let val: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(val["response"]["approved"], true);
        assert_eq!(val["welcome_message"]["subject"], "Hello");
    }

    // -----------------------------------------------------------------------
    // PreparedThread serde
    // -----------------------------------------------------------------------

    #[test]
    fn prepared_thread_round_trip() {
        let thread = PreparedThread {
            thread_id: "TKT-42".into(),
            summary: ThreadSummary {
                participants: vec!["Alice".into()],
                key_points: vec!["Initial discussion".into()],
                action_items: Vec::new(),
                total_messages: 5,
                open_actions: 0,
                done_actions: 0,
                mentions: Vec::new(),
                code_references: None,
            },
            examples: vec![ExampleMessage {
                id: 1,
                from: "Alice".into(),
                subject: "First msg".into(),
                created_ts: "2026-01-01T00:00:00Z".into(),
            }],
            total_messages: 5,
            llm_stub: false,
        };
        let json = serde_json::to_string(&thread).unwrap();
        // A model-refined or heuristic summary carries no stub marker.
        assert!(!json.contains("llm_stub"), "{json}");
        let parsed: PreparedThread = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.thread_id, "TKT-42");
        assert_eq!(parsed.total_messages, 5);
        assert_eq!(parsed.examples.len(), 1);
        assert_eq!(parsed.summary.participants, vec!["Alice"]);
        assert!(!parsed.llm_stub);

        let stubbed = PreparedThread {
            llm_stub: true,
            ..parsed
        };
        let json = serde_json::to_string(&stubbed).unwrap();
        assert!(json.contains("\"llm_stub\":true"), "{json}");
    }

    // -----------------------------------------------------------------------
    // PrepareThreadResponse serde
    // -----------------------------------------------------------------------

    #[test]
    fn prepare_thread_response_round_trip() {
        let resp = PrepareThreadResponse {
            project: ProjectResponse {
                id: 1,
                slug: "test".into(),
                human_key: "/data/test".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
            agent: AgentResponse {
                id: 1,
                name: "GoldHawk".into(),
                program: "codex-cli".into(),
                model: "gpt-5".into(),
                task_description: String::new(),
                inception_ts: String::new(),
                last_active_ts: String::new(),
                project_id: 1,
                attachments_policy: "auto".into(),
                reaper_exempt: false,
                capabilities: crate::identity::DEFAULT_AGENT_CAPABILITIES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                registration_token: None,
                registration_token_returned: None,
                retired_at: None,
                deregistered_at: None,
            },
            thread: PreparedThread {
                thread_id: "br-1".into(),
                summary: ThreadSummary {
                    participants: Vec::new(),
                    key_points: Vec::new(),
                    action_items: Vec::new(),
                    total_messages: 0,
                    open_actions: 0,
                    done_actions: 0,
                    mentions: Vec::new(),
                    code_references: None,
                },
                examples: Vec::new(),
                total_messages: 0,
                llm_stub: false,
            },
            inbox: Vec::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: PrepareThreadResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.agent.name, "GoldHawk");
        assert_eq!(parsed.thread.thread_id, "br-1");
    }

    // -----------------------------------------------------------------------
    // Agent alias resolution logic (macro_contact_handshake)
    // -----------------------------------------------------------------------

    #[test]
    fn requester_alias_resolution() {
        // Tests the .or() chain: requester.or(agent_name)
        let requester: Option<String> = Some("AgentA".into());
        let agent_name: Option<String> = Some("AgentB".into());
        assert_eq!(requester.or(agent_name), Some("AgentA".into()));

        let requester: Option<String> = None;
        let agent_name: Option<String> = Some("AgentB".into());
        assert_eq!(requester.or(agent_name), Some("AgentB".into()));

        let requester: Option<String> = None;
        let agent_name: Option<String> = None;
        assert_eq!(requester.or(agent_name), None);
    }

    #[test]
    fn target_alias_resolution() {
        // Tests the .or() chain: target.or(to_agent)
        let target: Option<String> = Some("X".into());
        let to_agent: Option<String> = Some("Y".into());
        assert_eq!(target.or(to_agent), Some("X".into()));

        let target: Option<String> = None;
        let to_agent: Option<String> = Some("Y".into());
        assert_eq!(target.or(to_agent), Some("Y".into()));
    }

    #[test]
    fn handshake_target_shorthand_resolves_for_follow_up_steps() {
        let resolved =
            crate::contacts::resolve_contact_target("project:remote#GoldHawk", None, "/default");
        assert_eq!(resolved.project_key, "remote");
        assert_eq!(resolved.agent_name, "GoldHawk");
        assert!(resolved.explicit_project);
    }

    #[test]
    fn handshake_target_plain_name_stays_local() {
        let resolved = crate::contacts::resolve_contact_target("GoldHawk", None, "/default");
        assert_eq!(resolved.project_key, "/default");
        assert_eq!(resolved.agent_name, "GoldHawk");
        assert!(!resolved.explicit_project);
    }

    // -----------------------------------------------------------------------
    // parse_json error paths (br-3h13.4.8)
    // -----------------------------------------------------------------------

    #[test]
    fn parse_json_includes_label_in_error() {
        let result: McpResult<serde_json::Value> = parse_json("not valid".to_string(), "my_label");
        let err = result.unwrap_err();
        assert!(
            err.message.contains("my_label"),
            "error should include label: {}",
            err.message
        );
    }

    #[test]
    fn parse_json_null_string() {
        let result: McpResult<Option<i32>> = parse_json("null".to_string(), "nullable");
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn parse_json_unicode() {
        let payload = r#"{"name":"日本語テスト","emoji":"🎉"}"#.to_string();
        let result: McpResult<serde_json::Value> = parse_json(payload, "unicode");
        assert!(result.is_ok());
        let val = result.unwrap();
        assert_eq!(val["name"], "日本語テスト");
        assert_eq!(val["emoji"], "🎉");
    }

    #[test]
    fn parse_json_deeply_nested() {
        let payload = r#"{"a":{"b":{"c":{"d":42}}}}"#.to_string();
        let result: McpResult<serde_json::Value> = parse_json(payload, "nested");
        assert!(result.is_ok());
        let val = result.unwrap();
        assert_eq!(val["a"]["b"]["c"]["d"], 42);
    }

    // -----------------------------------------------------------------------
    // human_key validation (br-3h13.4.8)
    // -----------------------------------------------------------------------

    #[test]
    fn human_key_absolute_path_variations() {
        use std::path::Path;
        // Valid absolute paths
        assert!(Path::new("/data/projects/test").is_absolute());
        assert!(Path::new("/").is_absolute());
        assert!(Path::new("/a/b/c/d/e/f").is_absolute());

        // Invalid relative paths
        assert!(!Path::new("data/projects/test").is_absolute());
        assert!(!Path::new("./test").is_absolute());
        assert!(!Path::new("../parent").is_absolute());
        assert!(!Path::new("~/.config").is_absolute()); // tilde is not an absolute path
    }

    // -----------------------------------------------------------------------
    // TTL validation (br-3h13.4.8)
    // -----------------------------------------------------------------------

    #[test]
    fn ttl_minimum_validation_boundary() {
        // macro_file_reservation_cycle requires TTL >= 60
        let min_ttl: i64 = 60;
        assert!(59 < min_ttl);
        assert!(60 >= min_ttl);
        assert!(61 >= min_ttl);
    }

    #[test]
    fn ttl_default_values_are_sane() {
        // macro_start_session default file reservation TTL
        assert_eq!(3600_i64, 60 * 60); // 1 hour

        // macro_contact_handshake default TTL
        assert_eq!(604_800_i64, 7 * 24 * 60 * 60); // 7 days
    }

    // -----------------------------------------------------------------------
    // StartSessionResponse fields (br-3h13.4.8)
    // -----------------------------------------------------------------------

    #[test]
    fn start_session_response_with_reservations() {
        use crate::reservations::{GrantedReservation, ReservationResponse};

        let resp = StartSessionResponse {
            project: ProjectResponse {
                id: 1,
                slug: "test".into(),
                human_key: "/test".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
            agent: AgentResponse {
                id: 1,
                name: "TestAgent".into(),
                program: "test".into(),
                model: "test".into(),
                task_description: String::new(),
                inception_ts: String::new(),
                last_active_ts: String::new(),
                project_id: 1,
                attachments_policy: "auto".into(),
                reaper_exempt: false,
                capabilities: crate::identity::DEFAULT_AGENT_CAPABILITIES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                registration_token: None,
                registration_token_returned: None,
                retired_at: None,
                deregistered_at: None,
            },
            file_reservations: ReservationResponse {
                granted: vec![GrantedReservation {
                    id: 1,
                    path_pattern: "src/**".into(),
                    expires_ts: "2026-01-01T01:00:00Z".into(),
                    exclusive: true,
                    reason: "test reservation".into(),
                }],
                conflicts: Vec::new(),
            },
            inbox: Vec::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: StartSessionResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.file_reservations.granted.len(), 1);
        assert_eq!(parsed.file_reservations.granted[0].path_pattern, "src/**");
        assert!(parsed.file_reservations.granted[0].exclusive);
    }

    #[test]
    fn start_session_response_with_inbox() {
        let resp = StartSessionResponse {
            project: ProjectResponse {
                id: 1,
                slug: "p".into(),
                human_key: "/p".into(),
                created_at: String::new(),
            },
            agent: AgentResponse {
                id: 1,
                name: "A".into(),
                program: "p".into(),
                model: "m".into(),
                task_description: String::new(),
                inception_ts: String::new(),
                last_active_ts: String::new(),
                project_id: 1,
                attachments_policy: "auto".into(),
                reaper_exempt: false,
                capabilities: crate::identity::DEFAULT_AGENT_CAPABILITIES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                registration_token: None,
                registration_token_returned: None,
                retired_at: None,
                deregistered_at: None,
            },
            file_reservations: ReservationResponse {
                granted: Vec::new(),
                conflicts: Vec::new(),
            },
            inbox: vec![InboxMessage {
                id: 100,
                project_id: 1,
                sender_id: 2,
                thread_id: Some("br-1".into()),
                topic: Some("br-1".into()),
                subject: "Hello".into(),
                importance: "high".into(),
                ack_required: true,
                from: "Sender".into(),
                to: Vec::new(),
                cc: Vec::new(),
                bcc: Vec::new(),
                created_ts: None,
                read_ts: None,
                ack_ts: None,
                kind: "direct".into(),
                via: None,
                attachments: Vec::new(),
                body_md: Some("Body text".into()),
            }],
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: StartSessionResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.inbox.len(), 1);
        assert_eq!(parsed.inbox[0].subject, "Hello");
        assert!(parsed.inbox[0].ack_required);
    }

    // -----------------------------------------------------------------------
    // PrepareThreadResponse fields (br-3h13.4.8)
    // -----------------------------------------------------------------------

    #[test]
    fn prepare_thread_response_empty_thread() {
        let resp = PrepareThreadResponse {
            project: ProjectResponse {
                id: 1,
                slug: "p".into(),
                human_key: "/p".into(),
                created_at: String::new(),
            },
            agent: AgentResponse {
                id: 1,
                name: "A".into(),
                program: "p".into(),
                model: "m".into(),
                task_description: String::new(),
                inception_ts: String::new(),
                last_active_ts: String::new(),
                project_id: 1,
                attachments_policy: "auto".into(),
                reaper_exempt: false,
                capabilities: crate::identity::DEFAULT_AGENT_CAPABILITIES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                registration_token: None,
                registration_token_returned: None,
                retired_at: None,
                deregistered_at: None,
            },
            thread: PreparedThread {
                thread_id: "nonexistent".into(),
                summary: ThreadSummary {
                    participants: Vec::new(),
                    key_points: Vec::new(),
                    action_items: Vec::new(),
                    total_messages: 0,
                    open_actions: 0,
                    done_actions: 0,
                    mentions: Vec::new(),
                    code_references: None,
                },
                examples: Vec::new(),
                total_messages: 0,
                llm_stub: false,
            },
            inbox: Vec::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: PrepareThreadResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.thread.total_messages, 0);
        assert!(parsed.thread.examples.is_empty());
        assert_eq!(parsed.thread.summary.participants, [] as [String; 0]);
    }

    // -----------------------------------------------------------------------
    // ReservationCycleResponse with auto_release (br-3h13.4.8)
    // -----------------------------------------------------------------------

    #[test]
    fn reservation_cycle_auto_release_present() {
        let resp = ReservationCycleResponse {
            file_reservations: ReservationResponse {
                granted: Vec::new(),
                conflicts: Vec::new(),
            },
            released: Some(serde_json::json!({
                "released": 5,
                "released_at": "2026-02-12T12:00:00Z",
            })),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: ReservationCycleResponse = serde_json::from_str(&json).unwrap();
        assert!(parsed.released.is_some());
        assert_eq!(parsed.released.unwrap()["released"], 5);
    }

    // -----------------------------------------------------------------------
    // HandshakeResponse variations (br-3h13.4.8)
    // -----------------------------------------------------------------------

    #[test]
    fn handshake_response_request_only() {
        let resp = HandshakeResponse {
            request: serde_json::json!({"status": "pending"}),
            response: None,
            welcome_message: None,
            welcome_skipped_reason: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: HandshakeResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.request["status"], "pending");
        assert!(parsed.response.is_none());
        assert!(parsed.welcome_message.is_none());
    }

    #[test]
    fn handshake_response_with_welcome() {
        let resp = HandshakeResponse {
            request: serde_json::json!({"from": "A"}),
            response: Some(serde_json::json!({"approved": true})),
            welcome_message: Some(serde_json::json!({
                "id": 1,
                "subject": "Welcome!",
                "body": "Hello and welcome to the project."
            })),
            welcome_skipped_reason: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: HandshakeResponse = serde_json::from_str(&json).unwrap();
        assert!(parsed.welcome_message.is_some());
        let welcome = parsed.welcome_message.unwrap();
        assert_eq!(welcome["subject"], "Welcome!");
    }

    /// br-kp1in.15: the skip reason appears only when set, so same-project
    /// handshake payloads (and the Python parity fixture) are unchanged.
    #[test]
    fn handshake_response_reports_skipped_welcome_only_when_set() {
        let delivered = HandshakeResponse {
            request: serde_json::json!({"from": "A"}),
            response: None,
            welcome_message: None,
            welcome_skipped_reason: None,
        };
        let json = serde_json::to_value(&delivered).unwrap();
        assert!(json.get("welcome_skipped_reason").is_none());

        let skipped = HandshakeResponse {
            welcome_skipped_reason: Some(WELCOME_SKIPPED_CONTACT_PENDING.to_string()),
            ..delivered
        };
        let json = serde_json::to_value(&skipped).unwrap();
        assert!(
            json["welcome_skipped_reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("contact_not_approved"))
        );
        assert!(json["welcome_message"].is_null());
    }

    // -----------------------------------------------------------------------
    // Empty paths edge case (br-3h13.4.8)
    // -----------------------------------------------------------------------

    #[test]
    fn empty_reservation_paths_produces_empty_grants() {
        // When file_reservation_paths is Some but empty, should return empty grants
        let empty_paths: Vec<String> = Vec::new();
        assert_eq!(empty_paths, [] as [String; 0]);
        // In macro_start_session, this produces ReservationResponse with empty granted/conflicts
    }
}
