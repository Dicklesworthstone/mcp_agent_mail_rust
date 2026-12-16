//! Product cluster tools (cross-project operations)
//!
//! Ported from legacy Python:
//! - Feature-gated behind `WORKTREES_ENABLED=1`
//! - Products are global (not per-project)
//! - Product keys may match `product_uid` or `name`
//! - Cross-project search/inbox/thread summary operate across linked projects

use asupersync::Cx;
use fastmcp::prelude::*;
use mcp_agent_mail_core::{
    Config, TailLatencyPhaseLedger, TailLatencyPhaseRecorder,
    append_tail_latency_evidence_if_configured,
};
use mcp_agent_mail_db::queries::ThreadMessageRow;
use mcp_agent_mail_db::search_planner::MessageSearchCursorScope;
use mcp_agent_mail_db::{DbError, DbPool, ProductRow, micros_to_iso};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::llm;
use crate::messaging::InboxMessage;
use crate::search::{ExampleMessage, ThreadSummary};
#[cfg(test)]
use crate::tool_util::get_db_pool;
use crate::tool_util::{
    db_error_to_mcp_error, db_outcome_to_mcp_result, get_db_pool_for_request, get_read_db_pool,
    legacy_tool_error, parse_attachment_metadata_json, parse_recipients_lists,
    resolve_existing_project,
};

static PRODUCT_UID_COUNTER: AtomicU64 = AtomicU64::new(0);
const PRODUCT_TOOL_LIMIT_MAX_I32: i32 = 1000;
const PRODUCT_TOOL_LIMIT_MAX: usize = 1000;

fn emit_tail_latency_evidence(ledger: &TailLatencyPhaseLedger) {
    if let Err(error) = append_tail_latency_evidence_if_configured(ledger) {
        tracing::debug!(
            operation = %ledger.operation,
            error = %error,
            "failed to append tail-latency phase ledger evidence"
        );
    }
}

fn worktrees_required() -> McpError {
    legacy_tool_error(
        "FEATURE_DISABLED",
        "Product Bus is disabled. Enable WORKTREES_ENABLED to use this tool.",
        true,
        serde_json::json!({ "feature": "worktrees", "env_var": "WORKTREES_ENABLED" }),
    )
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_hex_uid(candidate: &str) -> bool {
    let s = candidate.trim();
    if s.len() < 8 || s.len() > 64 {
        return false;
    }
    s.chars().all(|c| c.is_ascii_hexdigit())
}

fn generate_product_uid(now_micros: i64) -> String {
    use std::fmt::Write;
    let seq = PRODUCT_UID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let mut out = String::with_capacity(32);
    // Format directly into the output buffer
    #[allow(clippy::cast_sign_loss)]
    let time_component = now_micros as u64;
    let _ = write!(out, "{time_component:016x}{pid:08x}{seq:08x}");

    if out.len() > 32 {
        // If it somehow exceeds 32 chars, we keep the rightmost 32 chars
        // to ensure we keep the sequence number and least significant bits of time/pid.
        let start = out.len() - 32;
        out.drain(0..start);
    }
    out
}

fn parse_fetch_inbox_product_limit(limit: Option<i32>) -> McpResult<usize> {
    let mut msg_limit = limit.unwrap_or(20);
    if msg_limit < 1 {
        return Err(legacy_tool_error(
            "INVALID_LIMIT",
            format!("limit must be at least 1, got {msg_limit}. Use a positive integer."),
            true,
            serde_json::json!({ "provided": msg_limit, "min": 1, "max": PRODUCT_TOOL_LIMIT_MAX }),
        ));
    }
    if msg_limit > PRODUCT_TOOL_LIMIT_MAX_I32 {
        tracing::info!(
            "fetch_inbox_product limit {} is very large; capping at 1000",
            msg_limit
        );
        msg_limit = PRODUCT_TOOL_LIMIT_MAX_I32;
    }
    usize::try_from(msg_limit).map_err(|_| {
        legacy_tool_error(
            "INVALID_LIMIT",
            format!("limit exceeds supported range: {msg_limit}"),
            true,
            serde_json::json!({ "provided": msg_limit, "min": 1, "max": PRODUCT_TOOL_LIMIT_MAX }),
        )
    })
}

fn parse_product_since_ts(since_ts: Option<&str>) -> McpResult<Option<i64>> {
    since_ts
        .map(|timestamp| {
            mcp_agent_mail_db::iso_to_micros(timestamp).ok_or_else(|| {
                legacy_tool_error(
                    "INVALID_TIMESTAMP",
                    format!("Invalid since_ts format: {timestamp:?}. Expected ISO-8601."),
                    true,
                    serde_json::json!({
                        "provided": timestamp,
                        "expected_format": "YYYY-MM-DDTHH:MM:SS+HH:MM",
                    }),
                )
            })
        })
        .transpose()
}

fn validate_product_inbox_agent_name(agent_name: &str) -> McpResult<()> {
    if agent_name.trim().is_empty() {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "Agent name cannot be empty. Provide a valid agent name.",
            true,
            serde_json::json!({"parameter":"agent_name","provided":agent_name}),
        ));
    }

    const AGENT_PLACEHOLDER_PATTERNS: &[&str] = &[
        "YOUR_AGENT",
        "YOUR_AGENT_NAME",
        "AGENT_NAME",
        "PLACEHOLDER",
        "<AGENT>",
        "{AGENT}",
        "$AGENT",
    ];
    let name_upper = agent_name.trim().to_ascii_uppercase();
    for pattern in AGENT_PLACEHOLDER_PATTERNS {
        if name_upper.contains(pattern) || name_upper == *pattern {
            return Err(legacy_tool_error(
                "CONFIGURATION_ERROR",
                format!(
                    "Detected placeholder value '{agent_name}' instead of a real agent name. \
                     Replace placeholder values with your actual agent name."
                ),
                true,
                serde_json::json!({
                    "parameter": "agent_name",
                    "provided": agent_name,
                    "detected_placeholder": pattern,
                    "fix_hint": "Update AGENT_MAIL_AGENT or agent_name in your configuration",
                }),
            ));
        }
    }

    Ok(())
}

fn parse_product_thread_limit(per_thread_limit: Option<i32>) -> McpResult<usize> {
    let msg_limit_raw = per_thread_limit.unwrap_or(50);
    if msg_limit_raw < 1 {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "Invalid argument value: per_thread_limit must be at least 1. Check that all parameters have valid values.",
            true,
            serde_json::json!({"field":"per_thread_limit","error_detail":msg_limit_raw}),
        ));
    }
    let msg_limit = usize::try_from(msg_limit_raw).map_err(|_| {
        legacy_tool_error(
            "INVALID_ARGUMENT",
            "Invalid argument value: per_thread_limit exceeds supported range. Check that all parameters have valid values.",
            true,
            serde_json::json!({"field":"per_thread_limit","error_detail":msg_limit_raw}),
        )
    })?;
    Ok(msg_limit.min(PRODUCT_TOOL_LIMIT_MAX))
}

fn sort_product_thread_rows(rows: &mut [ThreadMessageRow]) {
    rows.sort_by(|a, b| {
        a.created_ts
            .cmp(&b.created_ts)
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn prune_product_thread_rows_to_limit(rows: &mut Vec<ThreadMessageRow>, msg_limit: usize) {
    if rows.len() <= msg_limit {
        return;
    }

    sort_product_thread_rows(rows);
    let start_idx = rows.len() - msg_limit;
    rows.drain(..start_idx);
}

fn parse_product_search_limit(limit: Option<i32>) -> usize {
    let max_results_raw = match limit {
        Some(value) if value > 0 => value.clamp(1, PRODUCT_TOOL_LIMIT_MAX_I32),
        _ => 20,
    };
    max_results_raw.unsigned_abs() as usize
}

fn invalid_product_search_cursor() -> McpError {
    legacy_tool_error(
        "INVALID_ARGUMENT",
        "invalid product search cursor. Use next_cursor from the same product, linked projects, query, filters, and read route, or start again without cursor.",
        true,
        serde_json::json!({"field": "cursor"}),
    )
}

fn missing_linked_project_placeholder(project_id: i64) -> String {
    format!("[unknown-project-{project_id}]")
}

fn project_is_missing_link_target(project: &mcp_agent_mail_db::ProjectRow) -> bool {
    let project_id = project.id.unwrap_or(0);
    let placeholder = missing_linked_project_placeholder(project_id);
    project.slug == placeholder && project.human_key == placeholder
}

fn product_partial_failures_for_projects(
    projects: &[mcp_agent_mail_db::ProjectRow],
) -> Vec<ProductPartialFailure> {
    projects
        .iter()
        .filter(|project| project_is_missing_link_target(project))
        .map(|project| {
            let project_id = project.id.unwrap_or(0);
            ProductPartialFailure {
                project_id,
                reason_code: "linked_project_missing".to_string(),
                reason: "product_project_links references a project id with no projects row"
                    .to_string(),
                remediation_command: "am doctor reconstruct".to_string(),
            }
        })
        .collect()
}

fn merge_product_partial_failure_diagnostics(
    diagnostics: Option<crate::search::SearchDiagnostics>,
    partial_failures: &[ProductPartialFailure],
    operation_label: &str,
) -> Option<crate::search::SearchDiagnostics> {
    if partial_failures.is_empty() {
        return diagnostics;
    }

    let mut diagnostics = diagnostics.unwrap_or_else(|| crate::search::SearchDiagnostics {
        degraded: true,
        fallback_mode: Some("product_partial_failure".to_string()),
        ..Default::default()
    });
    diagnostics.degraded = true;
    if diagnostics.fallback_mode.is_none() {
        diagnostics.fallback_mode = Some("product_partial_failure".to_string());
    }
    let hint = format!(
        "Run `am doctor reconstruct` and re-run {operation_label} to verify missing linked projects are restored."
    );
    if !diagnostics
        .remediation_hints
        .iter()
        .any(|existing| existing == &hint)
    {
        diagnostics.remediation_hints.push(hint);
    }
    Some(diagnostics)
}

fn merge_product_search_diagnostics(
    diagnostics: Option<crate::search::SearchDiagnostics>,
    partial_failures: &[ProductPartialFailure],
    index_health: &mcp_agent_mail_db::search_service::LexicalBackfillHealth,
) -> Option<crate::search::SearchDiagnostics> {
    let diagnostics =
        merge_product_partial_failure_diagnostics(diagnostics, partial_failures, "product search");
    crate::search::merge_search_index_diagnostics(diagnostics, index_health)
}

async fn get_product_by_key(cx: &Cx, pool: &DbPool, key: &str) -> McpResult<Option<ProductRow>> {
    match mcp_agent_mail_db::queries::get_product_by_key(cx, pool, key).await {
        Outcome::Ok(product) => Ok(Some(product)),
        Outcome::Err(DbError::NotFound { .. }) => Ok(None),
        Outcome::Err(err) => Err(db_error_to_mcp_error(err)),
        Outcome::Cancelled(_) => Err(McpError::request_cancelled()),
        Outcome::Panicked(panic) => Err(McpError::internal_error(format!(
            "Internal panic: {}",
            panic.message()
        ))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductResponse {
    pub id: i64,
    pub product_uid: String,
    pub name: String,
    pub created_at: String,
}

/// Ensure a Product exists. If not, create one.
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Ensure a Product exists. If not, create one.\n\n- product_key may be a product_uid or a name\n- If both are absent, error"
)]
pub async fn ensure_product(
    ctx: &McpContext,
    product_key: Option<String>,
    name: Option<String>,
) -> McpResult<String> {
    let config = &Config::get();
    if !config.worktrees_enabled {
        return Err(worktrees_required());
    }

    let key_raw = product_key
        .as_deref()
        .or(name.as_deref())
        .unwrap_or("")
        .trim();
    if key_raw.is_empty() {
        return Err(legacy_tool_error(
            "MISSING_FIELD",
            "Provide product_key or name.",
            true,
            serde_json::json!({ "field": "product_key" }),
        ));
    }

    let pool = get_db_pool_for_request(ctx)?;
    let requested_uid = product_key
        .as_deref()
        .filter(|key| is_hex_uid(key))
        .map(|key| key.trim().to_ascii_lowercase());
    let lookup_key = requested_uid.as_deref().unwrap_or(key_raw);
    let existing_by_key = get_product_by_key(ctx.cx(), &pool, lookup_key).await?;
    let now = mcp_agent_mail_db::now_micros();
    let mut uid = requested_uid
        .clone()
        .unwrap_or_else(|| generate_product_uid(now));
    let display_name_raw = name.as_deref().unwrap_or(key_raw);
    let mut display_name = collapse_whitespace(display_name_raw)
        .chars()
        .take(255)
        .collect::<String>();
    if display_name.is_empty() {
        display_name = uid.clone();
    }

    // A key that is neither the product's uid nor its name (e.g. key
    // "core-suite", name "Core Suite") misses the lookup above; without this
    // a repeat call would collide with the UNIQUE name instead of returning
    // the product it created.
    let existing_by_name = if existing_by_key.is_none() && display_name != lookup_key {
        get_product_by_key(ctx.cx(), &pool, &display_name).await?
    } else {
        None
    };
    if let Some(existing) = existing_by_key.or(existing_by_name) {
        if requested_uid
            .as_deref()
            .is_some_and(|requested| requested != existing.product_uid)
        {
            return Err(db_error_to_mcp_error(DbError::InvalidArgument {
                field: "product_key",
                message: format!(
                    "requested product uid {uid:?} conflicts with product {:?} ({:?})",
                    existing.product_uid, existing.name
                ),
            }));
        }
        uid = existing.product_uid;
        if name.is_none() {
            display_name = existing.name;
        }
    }
    // Existing products also use the mutation helper so every path validates
    // the stable uid/name binding.
    let row = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::ensure_product(
            ctx.cx(),
            &pool,
            Some(uid.as_str()),
            Some(display_name.as_str()),
        )
        .await,
    )?;

    let response = ProductResponse {
        id: row.id.unwrap_or(0),
        product_uid: row.product_uid,
        name: row.name,
        created_at: micros_to_iso(row.created_at),
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductSummary {
    pub id: i64,
    pub product_uid: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub id: i64,
    pub slug: String,
    pub human_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductsLinkResponse {
    pub product: ProductSummary,
    pub project: ProjectSummary,
    pub linked: bool,
}

/// Link a project into a product (idempotent).
///
/// # Conformance
/// Python-parity.
#[tool(description = "Link a project into a product (idempotent).")]
pub async fn products_link(
    ctx: &McpContext,
    product_key: String,
    project_key: String,
) -> McpResult<String> {
    let config = &Config::get();
    if !config.worktrees_enabled {
        return Err(worktrees_required());
    }

    let pool = get_db_pool_for_request(ctx)?;

    let product = get_product_by_key(ctx.cx(), &pool, product_key.trim())
        .await?
        .ok_or_else(|| {
            legacy_tool_error(
                "NOT_FOUND",
                format!("Product not found: {product_key}"),
                true,
                serde_json::json!({ "entity": "Product", "identifier": product_key }),
            )
        })?;

    // Link an existing project; a typo'd key must not create and link a new one.
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let product_id = product.id.unwrap_or(0);
    let project_id = project.id.unwrap_or(0);

    let _ = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::link_product_to_projects(
            ctx.cx(),
            &pool,
            product_id,
            &[project_id],
        )
        .await,
    )?;

    let response = ProductsLinkResponse {
        product: ProductSummary {
            id: product_id,
            product_uid: product.product_uid,
            name: product.name,
        },
        project: ProjectSummary {
            id: project_id,
            slug: project.slug,
            human_key: project.human_key,
        },
        linked: true,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductSearchItem {
    pub id: i64,
    pub subject: String,
    pub importance: String,
    pub ack_required: i32,
    pub created_ts: Option<String>,
    pub thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    pub from: String,
    pub project_id: i64,
    /// Message body (Markdown). Populated only when the caller passes
    /// `include_body_md=true`; otherwise omitted from the JSON envelope so
    /// FTS5 result lists stay cheap by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_md: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProductPartialFailure {
    pub project_id: i64,
    pub reason_code: String,
    pub reason: String,
    pub remediation_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductSearchResponse {
    pub result: Vec<ProductSearchItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistance: Option<mcp_agent_mail_db::QueryAssistance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<crate::search::SearchDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partial_failures: Vec<ProductPartialFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductInboxResponse {
    pub messages: Vec<InboxMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<crate::search::SearchDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partial_failures: Vec<ProductPartialFailure>,
}

/// Product thread summary response wrapper.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductThreadSummaryResponse {
    pub thread_id: String,
    pub summary: ThreadSummary,
    pub examples: Vec<ExampleMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<crate::search::SearchDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partial_failures: Vec<ProductPartialFailure>,
    /// True when the summary was refined with the conformance fixture's
    /// canned text instead of a model (test harness only; br-kp1in.21).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub llm_stub: bool,
}

/// Search across all projects linked to a product.
///
/// # Conformance
/// Python-parity.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
#[tool(
    description = "Search across all projects linked to a product using the unified Search V3 service.\n\nParameters\n----------\nproduct_key : str\n    Product identifier.\nquery : str\n    Search query string.\nlimit : int\n    Max results to return (default 20, max 1000).\ncursor : str\n    Stable pagination cursor for large result sets.\nproject : str\n    Optional project filter inside the product scope.\n    Aliases: `project_key_filter`, `project_slug`, `proj`.\nsender : str\n    Filter by sender agent name (exact match). Aliases: `from_agent`, `sender_name`.\nimportance : str\n    Filter by importance level(s). Comma-separated: \"low\", \"normal\", \"high\", \"urgent\".\nthread_id : str\n    Filter by thread ID (exact match).\ndate_start : str\n    Inclusive lower bound for created timestamp.\ndate_end : str\n    Inclusive upper bound for created timestamp.\n    Aliases for start: `date_from`, `after`, `since`.\n    Aliases for end: `date_to`, `before`, `until`.\n\nReturns\n-------\ndict\n    { result: [{ id, subject, importance, ack_required, created_ts, thread_id, from, project_id }], assistance?, next_cursor?, diagnostics? }\n\nRust extension\n--------------\nSet `include_body_md=true` to include the full `body_md` field on each result. Use this when the caller intends to read message contents directly from search output rather than via `fetch_inbox_product` or `resource://thread/...`."
)]
pub async fn search_messages_product(
    ctx: &McpContext,
    product_key: String,
    query: String,
    limit: Option<i32>,
    cursor: Option<String>,
    project: Option<String>,
    project_key_filter: Option<String>,
    project_slug: Option<String>,
    proj: Option<String>,
    sender: Option<String>,
    from_agent: Option<String>,
    sender_name: Option<String>,
    importance: Option<String>,
    thread_id: Option<String>,
    ranking: Option<String>,
    date_start: Option<String>,
    date_end: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    after: Option<String>,
    before: Option<String>,
    since: Option<String>,
    until: Option<String>,
    include_body_md: Option<bool>,
) -> McpResult<String> {
    let mut phase = TailLatencyPhaseRecorder::new("search_messages_product");
    phase.mark("queue_wait");
    let include_body_md = include_body_md.unwrap_or(false);
    phase.set_include_bodies(include_body_md);
    let config = &Config::get();
    if !config.worktrees_enabled {
        return Err(worktrees_required());
    }

    let pool = get_read_db_pool(ctx.cx()).await?;
    let product = get_product_by_key(ctx.cx(), &pool, product_key.trim())
        .await?
        .ok_or_else(|| {
            legacy_tool_error(
                "NOT_FOUND",
                format!("Product not found: {product_key}"),
                true,
                serde_json::json!({ "entity": "Product", "identifier": product_key }),
            )
        })?;
    let product_id = product.id.unwrap_or(0);
    phase.mark("product_scope_resolution");

    let trimmed = query.trim();
    if let Some(token) = cursor.as_deref()
        && (trimmed.is_empty() || !MessageSearchCursorScope::accepts_product_syntax(token))
    {
        return Err(invalid_product_search_cursor());
    }
    if trimmed.is_empty() {
        let product_projects = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::list_product_projects(ctx.cx(), &pool, product_id).await,
        )?;
        let partial_failures = product_partial_failures_for_projects(&product_projects);
        phase.mark("product_project_scope_resolution");
        phase.set_rows_returned(0);
        phase.mark("empty_query_short_circuit");
        let diagnostics =
            merge_product_partial_failure_diagnostics(None, &partial_failures, "product search");
        let response = ProductSearchResponse {
            result: Vec::new(),
            assistance: None,
            next_cursor: None,
            diagnostics,
            partial_failures,
        };
        let response = serde_json::to_string(&response)
            .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))?;
        phase.mark("json_serialization");
        emit_tail_latency_evidence(&phase.finish("ok"));
        return Ok(response);
    }

    let max_results = parse_product_search_limit(limit);

    // Parse optional ranking mode
    let ranking_mode = match &ranking {
        Some(r) => crate::search::parse_search_mode(r)?,
        None => mcp_agent_mail_db::search_planner::RankingMode::default(),
    };

    // Parse optional filters (reuse helpers from search module)
    let importance_filter = match &importance {
        Some(imp) => crate::search::parse_importance_list(imp)?,
        None => Vec::new(),
    };
    let sender_filter = crate::search::resolve_text_filter_alias(
        "sender",
        sender,
        &[("from_agent", from_agent), ("sender_name", sender_name)],
    )?
    .map(crate::search::normalize_sender_filter);
    let sender_direction = crate::search::sender_filter_direction(sender_filter.is_some());
    let project_filter = crate::search::resolve_text_filter_alias(
        "project",
        project,
        &[
            ("project_key_filter", project_key_filter),
            ("project_slug", project_slug),
            ("proj", proj),
        ],
    )?;
    let time_range = crate::search::parse_time_range_with_aliases(
        date_start,
        date_end,
        &[("date_from", date_from), ("after", after), ("since", since)],
        &[("date_to", date_to), ("before", before), ("until", until)],
    )?;
    // The project filter narrows within the product; it must not create a
    // project from a typo'd key.
    let scoped_project = if let Some(project_selector) = project_filter {
        Some(resolve_existing_project(ctx, &pool, &project_selector).await?)
    } else {
        None
    };
    let scoped_project_id = scoped_project.as_ref().and_then(|project| project.id);
    phase.mark("argument_filter_resolution");
    let product_projects = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_product_projects(ctx.cx(), &pool, product_id).await,
    )?;
    // Reject an unrelated project explicitly. The planner also enforces
    // membership at execution time, including for inline project hints.
    if let Some(project) = &scoped_project
        && !product_projects
            .iter()
            .any(|linked| linked.id == project.id)
    {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Project '{}' is not linked to this product; link it with products_link or drop the project filter.",
                project.slug
            ),
            true,
            serde_json::json!({ "field": "project", "project": project.slug }),
        ));
    }
    let partial_failures = product_partial_failures_for_projects(&product_projects);
    phase.mark("product_project_scope_resolution");

    // Resolve the complete request before accepting its continuation.
    let mut search_query = mcp_agent_mail_db::search_planner::SearchQuery {
        text: trimmed.to_string(),
        doc_kind: mcp_agent_mail_db::search_planner::DocKind::Message,
        project_id: scoped_project_id,
        product_id: Some(product_id),
        importance: importance_filter,
        direction: sender_direction,
        agent_name: sender_filter,
        thread_id,
        ack_required: None,
        time_range,
        ranking: ranking_mode,
        limit: Some(max_results),
        cursor: None,
        // Collect explain internally to derive deterministic degraded diagnostics.
        explain: true,
        ..Default::default()
    };
    let project_slug = scoped_project.as_ref().map(|project| project.slug.as_str());
    let cursor_scope = if pool.live_sqlite_path().is_some() {
        MessageSearchCursorScope::product_live(
            &product.product_uid,
            project_slug,
            &product_projects,
            pool.source_sqlite_path(),
            pool.storage_root(),
            &search_query,
        )
    } else {
        MessageSearchCursorScope::product_snapshot(
            &product.product_uid,
            project_slug,
            &product_projects,
            pool.source_sqlite_path(),
            pool.storage_root(),
            &search_query,
        )
    };
    search_query.cursor = cursor
        .as_deref()
        .map(|token| {
            cursor_scope
                .position(token)
                .map(str::to_owned)
                .ok_or_else(invalid_product_search_cursor)
        })
        .transpose()?;
    phase.mark("planner_query_build");

    // Product search always routes through the unified Search V3 service.
    let search_options = mcp_agent_mail_db::search_service::SearchOptions {
        track_telemetry: true,
        surface: Some("search_messages_product"),
        ..Default::default()
    };
    let planner_response = db_outcome_to_mcp_result(
        mcp_agent_mail_db::search_service::execute_search(
            ctx.cx(),
            &pool,
            &search_query,
            &search_options,
        )
        .await,
    )?;
    phase.mark("search_service_query");

    let result: Vec<ProductSearchItem> = planner_response
        .results
        .into_iter()
        .map(|row| {
            let r = row.result;
            ProductSearchItem {
                id: r.id,
                subject: r.title,
                importance: r.importance.unwrap_or_default(),
                ack_required: i32::from(r.ack_required.unwrap_or(false)),
                created_ts: r.created_ts.map(micros_to_iso),
                thread_id: r.thread_id,
                topic: r.topic,
                from: r.from_agent.unwrap_or_default(),
                project_id: r.project_id.unwrap_or(0),
                body_md: if include_body_md { Some(r.body) } else { None },
            }
        })
        .collect();
    phase.set_rows_returned(result.len());
    phase.mark(if include_body_md {
        "body_hydration_and_row_materialization"
    } else {
        "row_materialization"
    });

    let diagnostics = merge_product_search_diagnostics(
        crate::search::derive_search_diagnostics(planner_response.explain.as_ref()),
        &partial_failures,
        &mcp_agent_mail_db::search_service::lexical_backfill_health(&pool),
    );
    phase.mark("diagnostics_derivation");
    let response = ProductSearchResponse {
        result,
        assistance: planner_response.assistance,
        next_cursor: planner_response
            .next_cursor
            .as_deref()
            .map(|position| cursor_scope.bind(position)),
        diagnostics,
        partial_failures,
    };
    let response = serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))?;
    phase.mark("json_serialization");
    emit_tail_latency_evidence(&phase.finish("ok"));
    Ok(response)
}

/// Retrieve recent messages for an agent across all projects linked to a product (non-mutating).
///
/// # Conformance
/// Python-parity.
#[allow(clippy::items_after_statements, clippy::too_many_lines)]
#[tool(
    description = "Retrieve recent messages for an agent across all projects linked to a product (non-mutating)."
)]
pub async fn fetch_inbox_product(
    ctx: &McpContext,
    product_key: String,
    agent_name: String,
    limit: Option<i32>,
    urgent_only: Option<bool>,
    include_bodies: Option<bool>,
    since_ts: Option<String>,
) -> McpResult<String> {
    let mut phase = TailLatencyPhaseRecorder::new("fetch_inbox_product");
    phase.mark("queue_wait");
    let agent_name = mcp_agent_mail_core::models::normalize_agent_name(&agent_name)
        .unwrap_or_else(|| agent_name.trim().to_string());

    let config = &Config::get();
    if !config.worktrees_enabled {
        return Err(worktrees_required());
    }

    // Validate the caller's scope before any mailbox admission or lookup. An
    // invalid incremental timestamp must never turn into an unfiltered inbox.
    let max_messages = parse_fetch_inbox_product_limit(limit)?;
    let urgent = urgent_only.unwrap_or(false);
    let with_bodies = include_bodies.unwrap_or(false);
    phase.set_include_bodies(with_bodies);
    let since_micros = parse_product_since_ts(since_ts.as_deref())?;
    validate_product_inbox_agent_name(&agent_name)?;
    phase.mark("argument_validation");

    let pool = get_read_db_pool(ctx.cx()).await?;
    let product = get_product_by_key(ctx.cx(), &pool, product_key.trim())
        .await?
        .ok_or_else(|| {
            legacy_tool_error(
                "NOT_FOUND",
                format!("Product not found: {product_key}"),
                true,
                serde_json::json!({ "entity": "Product", "identifier": product_key }),
            )
        })?;
    let product_id = product.id.unwrap_or(0);
    phase.mark("product_scope_resolution");

    let product_projects = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_product_projects(ctx.cx(), &pool, product_id).await,
    )?;
    let partial_failures = product_partial_failures_for_projects(&product_projects);
    phase.mark("product_project_scope_resolution");

    // Resolve canonical viewers once, before returning any project data.
    // Pin the fan-in to those exact IDs so concurrent link/registration
    // changes cannot introduce an identity that was never authorized.
    let viewers = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::product_inbox_agents(ctx.cx(), &pool, product_id, &agent_name)
            .await,
    )?;
    for viewer in &viewers {
        crate::session_identity::authorize_actor(ctx, viewer, false, "read the product inbox")?;
    }
    let viewer_ids: Vec<i64> = viewers.iter().filter_map(|viewer| viewer.id).collect();
    let rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::product_inbox::fetch_inbox_for_product_agent_scoped(
            ctx.cx(),
            &pool,
            product_id,
            &agent_name,
            &viewer_ids,
            urgent,
            since_micros,
            max_messages,
            with_bodies,
        )
        .await,
    )?;
    phase.mark("sqlite_query");

    let out: Vec<InboxMessage> = rows
        .into_iter()
        .map(|row| {
            let msg = row.message;
            let created_ts = msg.created_ts;
            let id = msg.id.unwrap_or(0);
            let recipients = parse_recipients_lists(&msg.recipients_json);
            InboxMessage {
                id,
                project_id: msg.project_id,
                sender_id: msg.sender_id,
                thread_id: msg.thread_id,
                topic: msg.topic,
                subject: msg.subject,
                importance: msg.importance,
                ack_required: msg.ack_required != 0,
                from: row.sender_name,
                to: recipients.to,
                cc: recipients.cc,
                bcc: Vec::new(),
                created_ts: Some(micros_to_iso(created_ts)),
                read_ts: row.read_ts.map(micros_to_iso),
                ack_ts: row.ack_ts.map(micros_to_iso),
                via: crate::messaging::inbox_via(&row.kind),
                kind: row.kind,
                attachments: parse_attachment_metadata_json(&msg.attachments),
                body_md: if with_bodies { Some(msg.body_md) } else { None },
            }
        })
        .collect();
    phase.set_rows_returned(out.len());
    phase.mark(if with_bodies {
        "body_hydration_and_row_materialization"
    } else {
        "row_materialization"
    });

    let response = if partial_failures.is_empty() {
        serde_json::to_string(&out)
    } else {
        let diagnostics =
            merge_product_partial_failure_diagnostics(None, &partial_failures, "product inbox");
        serde_json::to_string(&ProductInboxResponse {
            messages: out,
            diagnostics,
            partial_failures,
        })
    }
    .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))?;
    phase.mark("json_serialization");
    emit_tail_latency_evidence(&phase.finish("ok"));
    Ok(response)
}

/// Summarize a thread (by id or thread key) across all projects linked to a product.
///
/// # Conformance
/// Python-parity.
#[tool(
    description = "Summarize a thread (by id or thread key) across all projects linked to a product."
)]
#[allow(clippy::too_many_arguments)]
pub async fn summarize_thread_product(
    ctx: &McpContext,
    product_key: String,
    thread_id: String,
    include_examples: Option<bool>,
    llm_mode: Option<bool>,
    llm_model: Option<String>,
    per_thread_limit: Option<i32>,
) -> McpResult<String> {
    let config = &Config::get();
    if !config.worktrees_enabled {
        return Err(worktrees_required());
    }

    let pool = get_read_db_pool(ctx.cx()).await?;
    let product = get_product_by_key(ctx.cx(), &pool, product_key.trim())
        .await?
        .ok_or_else(|| {
            legacy_tool_error(
                "NOT_FOUND",
                format!("Product not found: {product_key}"),
                true,
                serde_json::json!({ "entity": "Product", "identifier": product_key }),
            )
        })?;
    let product_id = product.id.unwrap_or(0);

    let projects = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_product_projects(ctx.cx(), &pool, product_id).await,
    )?;
    let partial_failures = product_partial_failures_for_projects(&projects);

    let msg_limit = parse_product_thread_limit(per_thread_limit)?;
    let mut rows: Vec<ThreadMessageRow> = Vec::with_capacity(msg_limit);
    for p in &projects {
        let project_id = p.id.unwrap_or(0);
        let msgs = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::list_thread_messages(
                ctx.cx(),
                &pool,
                project_id,
                &thread_id,
                Some(msg_limit),
            )
            .await,
        )?;
        rows.extend(msgs);
        prune_product_thread_rows_to_limit(&mut rows, msg_limit);
    }

    sort_product_thread_rows(&mut rows);
    let use_llm = llm_mode.unwrap_or(true);
    let mut summary = crate::search::summarize_messages(&rows);

    // Optional LLM refinement (legacy parity: same merge semantics as summarize_thread).
    let mut llm_stub = false;
    if use_llm && config.llm_enabled {
        let start_idx = rows.len().saturating_sub(llm::MAX_MESSAGES_FOR_LLM);
        let msg_tuples: Vec<(i64, String, String, String)> = rows[start_idx..]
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
                        "summarize_thread_product.llm_skipped: could not parse LLM response"
                    );
                }
            }
            Err(e) => {
                tracing::debug!("summarize_thread_product.llm_skipped: {e}");
            }
        }
    }

    let with_examples = include_examples.unwrap_or(false);
    let mut examples = Vec::with_capacity(if with_examples { 10 } else { 0 });
    if with_examples {
        let start_idx = rows.len().saturating_sub(10);
        for row in &rows[start_idx..] {
            examples.push(ExampleMessage {
                id: row.id,
                from: row.from.clone(),
                subject: row.subject.clone(),
                created_ts: micros_to_iso(row.created_ts),
            });
        }
    }

    let diagnostics = merge_product_partial_failure_diagnostics(
        None,
        &partial_failures,
        "product thread summary",
    );
    let response = ProductThreadSummaryResponse {
        thread_id,
        summary,
        examples,
        diagnostics,
        partial_failures,
        llm_stub,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::internal_error(format!("JSON error: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use asupersync::Cx;
    use asupersync::runtime::RuntimeBuilder;
    use fastmcp::McpContext;
    use mcp_agent_mail_core::config::with_process_env_overrides_for_test;

    /// Seeding pool without a retained writer lease, so ordinary tests also
    /// exercise archive snapshot fallback when the live mailbox is behind.
    fn seed_pool() -> mcp_agent_mail_db::DbPool {
        get_db_pool().expect("db pool").clone()
    }

    async fn call_product_search_tool(
        ctx: &McpContext,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        let router = fastmcp_server::ServerBuilder::new("product-search-cursor-test", "0")
            .tool(crate::SearchMessagesProduct)
            .build()
            .into_router();
        let response = router
            .handle_tools_call(
                ctx,
                fastmcp::CallToolParams {
                    name: "search_messages_product".to_string(),
                    arguments: Some(arguments.clone()),
                    meta: None,
                },
                fastmcp_core::SessionState::new(),
                None,
                None,
            )
            .await
            .expect("registered product search tool call");
        assert_eq!(
            response.content.len(),
            1,
            "one serialized product search result"
        );
        let fastmcp::legacy_2024::LegacyContent::Text { text, .. } = &response.content[0] else {
            panic!("product search must return JSON text content");
        };
        if response.is_error {
            Err(crate::test_support::search_refusal(
                &crate::SearchMessagesProduct,
                ctx,
                arguments,
                text,
            )
            .await)
        } else {
            Ok(serde_json::from_str(text).expect("product search JSON"))
        }
    }

    #[test]
    fn product_search_cursor_binds_request_and_preserves_aliases_and_page_controls() {
        use mcp_agent_mail_db::search_planner::SearchCursor;
        use mcp_agent_mail_db::sqlmodel_core::Value;

        static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        crate::test_support::with_isolated_mailbox(
            &TEST_LOCK,
            "product search continuation",
            &[
                ("WORKTREES_ENABLED", "1"),
                ("MESSAGING_SESSION_IDENTITY", "0"),
                ("AM_SEARCH_ENGINE", "lexical"),
                ("AM_SEARCH_ENGINE_FOR_SEARCH_MESSAGES_PRODUCT", "lexical"),
            ],
            |_| {
                Config::reset_cached();
                RuntimeBuilder::current_thread().build().expect("runtime").block_on(async {
                    let cx = Cx::current().expect("runtime context");
                    let pool = seed_pool();
                    let conn = pool.acquire(&cx).await.into_result().expect("corpus connection");
                    conn.execute_raw(
                        "BEGIN IMMEDIATE;
                         INSERT INTO projects (id,slug,human_key,created_at) VALUES
                            (1,'cursor-alpha','/cursor-alpha',1),
                            (2,'cursor-beta','/cursor-beta',1),
                            (3,'cursor-outside','/cursor-outside',1);
                         INSERT INTO agents (id,project_id,name,program,model,inception_ts,last_active_ts) VALUES
                            (1,1,'BlueLake','test','test',1,1),
                            (2,1,'RedFox','test','test',1,1),
                            (3,2,'BlueLake','test','test',1,1),
                            (4,2,'RedFox','test','test',1,1),
                            (5,3,'BlueLake','test','test',1,1),
                            (6,3,'RedFox','test','test',1,1);
                         INSERT INTO products (id,product_uid,name,created_at) VALUES
                            (1,'11111111111111111111111111111111','cursor-product-a',1),
                            (2,'22222222222222222222222222222222','cursor-product-b',1);
                         INSERT INTO product_project_links (product_id,project_id,created_at) VALUES
                            (1,1,1),(1,2,1),(2,3,1);",
                    ).expect("linked product corpus");
                    for id in 1_i64..=8 {
                        let project_id = if id % 2 == 0 { 2 } else { 1 };
                        let sender_id = if project_id == 1 { 1 } else { 3 };
                        let importance = if id % 2 == 0 { "normal" } else { "high" };
                        conn.execute_sync(
                            "INSERT INTO messages (id,project_id,sender_id,subject,body_md,thread_id,importance,created_ts)
                             VALUES (?,?,?,'needle','needle body','thread-needle',?,?)",
                            &[
                                Value::BigInt(id), Value::BigInt(project_id), Value::BigInt(sender_id),
                                Value::Text(importance.to_string()), Value::BigInt(id * 1_000_000),
                            ],
                        ).expect("product message");
                        conn.execute_sync(
                            "INSERT INTO message_recipients (message_id,agent_id,kind) VALUES (?,?,'to')",
                            &[Value::BigInt(id), Value::BigInt(sender_id + 1)],
                        ).expect("product delivery");
                    }
                    conn.execute_raw(
                        "INSERT INTO messages (id,project_id,sender_id,subject,body_md,created_ts)
                            VALUES (100,3,5,'needle','foreign product body',100000000);
                         INSERT INTO message_recipients (message_id,agent_id,kind) VALUES (100,6,'to');
                         COMMIT;",
                    ).expect("foreign product message");
                    drop(conn);

                    let ctx = McpContext::new(cx, 1);
                    let arguments = serde_json::json!({
                        "product_key": "cursor-product-a",
                        "query": "needle",
                        "limit": 2,
                        "ranking": "recency",
                        "sender": "BlueLake",
                        "importance": "normal,high",
                        "date_start": "1970-01-01T00:00:00Z",
                        "date_end": "1970-01-02T00:00:00Z",
                    });
                    let first = call_product_search_tool(&ctx, arguments.clone())
                        .await.expect("first linked-product page");
                    assert_eq!(first["result"][0]["id"], 8);
                    assert_eq!(first["result"][1]["id"], 7);
                    assert_eq!(first["result"][0]["project_id"], 2);
                    assert_eq!(first["result"][1]["project_id"], 1);
                    let cursor = first["next_cursor"].as_str().expect("continuation");
                    assert!(cursor.starts_with("pl2:"));

                    for (field, value) in [
                        ("product_key", "cursor-product-b"),
                        ("query", "body"),
                        ("query", "needle thread:other"),
                        ("query", "   "),
                        ("project", "cursor-alpha"),
                        ("sender", "RedFox"),
                        ("importance", "normal"),
                        ("thread_id", "other"),
                        ("ranking", "relevance"),
                        ("date_start", "1970-01-01T00:00:01Z"),
                        ("date_end", "1970-01-03T00:00:00Z"),
                    ] {
                        let mut changed = arguments.clone();
                        changed["cursor"] = cursor.into();
                        changed[field] = value.into();
                        let error = call_product_search_tool(&ctx, changed)
                            .await.expect_err("different request must restart pagination");
                        assert_eq!(error["error"]["type"], "INVALID_ARGUMENT", "{field}");
                        assert_eq!(error["error"]["data"]["field"], "cursor", "{field}");
                    }
                    // Unsupported modes fail validation before cursor binding.
                    let mut invalid_mode = arguments.clone();
                    invalid_mode["cursor"] = cursor.into();
                    invalid_mode["ranking"] = "oldest".into();
                    let error = call_product_search_tool(&ctx, invalid_mode)
                        .await.expect_err("unsupported ranking must be rejected");
                    assert_eq!(error["error"]["type"], "INVALID_ARGUMENT");
                    assert_eq!(error["error"]["data"]["field"], "ranking");
                    assert_eq!(error["error"]["data"]["provided"], "oldest");

                    let suffix = cursor.split_once(':').unwrap().1;
                    for token in [
                        "garbage".to_string(),
                        SearchCursor { score: -8_000_000.0, id: 8 }.encode(),
                        format!("pl1:{suffix}"),
                        format!("ml2:{suffix}"),
                        format!("ms2:{suffix}"),
                        format!("ps2:{suffix}"),
                    ] {
                        let mut changed = arguments.clone();
                        changed["cursor"] = token.into();
                        let error = call_product_search_tool(&ctx, changed)
                            .await.expect_err("invalid or foreign cursor must not restart silently");
                        assert_eq!(error["error"]["data"]["field"], "cursor");
                    }

                    let mut continued = arguments.clone();
                    continued["cursor"] = cursor.into();
                    continued["product_key"] = "11111111111111111111111111111111".into();
                    continued["query"] = "  needle  ".into();
                    continued["limit"] = 3.into();
                    continued["include_body_md"] = true.into();
                    continued["sender"] = serde_json::Value::Null;
                    continued["from_agent"] = "BlueLake".into();
                    continued["importance"] = "HIGH,normal,high".into();
                    continued["date_start"] = serde_json::Value::Null;
                    continued["after"] = "1970-01-01T01:00:00+01:00".into();
                    continued["date_end"] = "1970-01-02T01:00:00+01:00".into();
                    let second = call_product_search_tool(&ctx, continued.clone())
                        .await.expect("normalized continuation");
                    let ids: Vec<_> = second["result"].as_array().unwrap().iter()
                        .map(|hit| hit["id"].as_i64().unwrap()).collect();
                    assert_eq!(ids, [6, 5, 4]);
                    assert_eq!(second["result"][0]["body_md"], "needle body");
                    continued["cursor"] = second["next_cursor"].clone();
                    continued["limit"] = 10.into();
                    let last = call_product_search_tool(&ctx, continued)
                        .await.expect("last linked-product page");
                    let ids: Vec<_> = last["result"].as_array().unwrap().iter()
                        .map(|hit| hit["id"].as_i64().unwrap()).collect();
                    assert_eq!(ids, [3, 2, 1]);
                    assert!(last["next_cursor"].is_null());

                    let mut scoped = arguments.clone();
                    scoped["project"] = "cursor-alpha".into();
                    scoped["limit"] = 1.into();
                    let first = call_product_search_tool(&ctx, scoped.clone())
                        .await.expect("project-filtered first page");
                    assert_eq!(first["result"][0]["id"], 7);
                    scoped["cursor"] = first["next_cursor"].clone();
                    scoped["project"] = serde_json::Value::Null;
                    scoped["project_key_filter"] = "/cursor-alpha".into();
                    scoped["limit"] = 2.into();
                    let next = call_product_search_tool(&ctx, scoped)
                        .await.expect("same resolved project through its path alias");
                    assert_eq!(next["result"][0]["id"], 5);
                    assert_eq!(next["result"][1]["id"], 3);

                    // Message 100 would be missed entirely by continuing from
                    // message 7 after linking the previously foreign project.
                    let conn = pool.acquire(ctx.cx()).await.into_result().expect("link connection");
                    conn.execute_raw(
                        "INSERT INTO product_project_links (product_id,project_id,created_at)
                         VALUES (1,3,1);",
                    ).expect("expand membership");
                    drop(conn);
                    let mut stale = arguments.clone();
                    stale["cursor"] = cursor.into();
                    let error = call_product_search_tool(&ctx, stale)
                        .await.expect_err("new membership requires a fresh search");
                    assert_eq!(error["error"]["type"], "INVALID_ARGUMENT");
                    assert_eq!(error["error"]["data"]["field"], "cursor");
                    let restarted = call_product_search_tool(&ctx, arguments)
                        .await.expect("restart without cursor");
                    assert_eq!(restarted["result"][0]["id"], 100);
                    assert_eq!(restarted["result"][1]["id"], 8);
                });
            },
        );
    }

    #[test]
    fn thread_and_product_reads_complete_while_a_durable_writer_remains_active() {
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;

        // The held lease changes a process-global counter. Run this real-tool
        // regression alone so parallel snapshot tests cannot mistake its
        // deliberate writer for activity belonging to their own fixtures.
        const CHILD: &str = "AM_TEST_ACTIVE_WRITER_PRODUCT_READS_CHILD";
        let current = std::thread::current();
        let name = current.name().expect("named libtest thread");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output =
                std::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args(["--exact", name, "--nocapture"])
                    .env(CHILD, name)
                    .output()
                    .expect("run isolated active-writer read test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed; 0 failed"),
                "isolated {name} failed: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        static WRITER_READ_TEST_LOCK: Mutex<()> = Mutex::new(());
        crate::test_support::with_isolated_mailbox(
            &WRITER_READ_TEST_LOCK,
            "thread and product reads with an active writer",
            &[
                ("WORKTREES_ENABLED", "1"),
                ("MESSAGING_SESSION_IDENTITY", "0"),
                ("AM_SEARCH_ENGINE", "lexical"),
            ],
            |mailbox| {
                Config::reset_cached();
                std::thread::scope(|scope| {
                    RuntimeBuilder::current_thread()
                        .build()
                        .expect("runtime")
                        .block_on(async {
                            let cx = Cx::current().expect("runtime context");
                            let pool = seed_pool();
                            let conn = pool.acquire(&cx).await.into_result().expect("seed connection");
                            conn.execute_raw(
                                r#"BEGIN IMMEDIATE;
                                 INSERT INTO projects (id,slug,human_key,created_at)
                                    VALUES (1,'writer-project','/writer-project',1);
                                 INSERT INTO agents (id,project_id,name,program,model,inception_ts,last_active_ts)
                                    VALUES (1,1,'RedFox','test','test',1,1),
                                           (2,1,'BlueLake','test','test',1,1);
                                 INSERT INTO products (id,product_uid,name,created_at)
                                    VALUES (1,'0123456789abcdef0123456789abcdef','writer-product',1);
                                 INSERT INTO product_project_links (product_id,project_id,created_at)
                                    VALUES (1,1,1);
                                 INSERT INTO messages (id,project_id,sender_id,thread_id,subject,body_md,created_ts,recipients_json)
                                    VALUES (41,1,1,'ACTIVE-WRITERS','deploy safely','Writer-safe summary message',2,
                                            '{"to":["BlueLake"],"cc":[],"bcc":[]}');
                                 INSERT INTO message_recipients (message_id,agent_id,kind)
                                    VALUES (41,2,'to');
                                 COMMIT;"#,
                            )
                            .expect("seed thread and product delivery");
                            drop(conn);

                            let (started_tx, started_rx) = mpsc::channel();
                            let (release_tx, release_rx) = mpsc::channel();
                            let writer = scope.spawn(move || {
                                let guard = crate::archive_read::WriteGuard::begin(
                                    &mailbox.storage_root,
                                    Some(&mailbox.database_path),
                                );
                                started_tx.send(()).expect("announce active writer");
                                // On regression, release the writer so this test fails
                                // without spending the 120-second snapshot deadline.
                                let readers_finished =
                                    release_rx.recv_timeout(Duration::from_secs(10)).is_ok();
                                drop(guard);
                                readers_finished
                            });
                            started_rx
                                .recv_timeout(Duration::from_secs(10))
                                .expect("writer starts");
                            let ctx = McpContext::new(cx, 1);
                            let thread = crate::search::summarize_thread(
                                &ctx,
                                "/writer-project".into(),
                                "ACTIVE-WRITERS".into(),
                                Some(true),
                                Some(false),
                                None,
                                None,
                            )
                            .await;
                            let inbox = fetch_inbox_product(
                                &ctx,
                                "writer-product".into(),
                                "BlueLake".into(),
                                Some(10),
                                Some(false),
                                Some(true),
                                None,
                            )
                            .await;
                            let product_thread = summarize_thread_product(
                                &ctx,
                                "writer-product".into(),
                                "ACTIVE-WRITERS".into(),
                                Some(true),
                                Some(false),
                                None,
                                None,
                            )
                            .await;
                            let search =
                                search_product_within(&ctx, "writer-product", "writer-project")
                                    .await;
                            let released_by_reader = release_tx.send(()).is_ok();
                            let readers_finished = writer.join().expect("writer thread");
                            assert!(
                                released_by_reader && readers_finished,
                                "read tools waited for the writer lease to end"
                            );

                            for response in [thread, product_thread] {
                                let summary: serde_json::Value =
                                    serde_json::from_str(&response.expect("thread summary"))
                                        .expect("summary JSON");
                                assert_eq!(summary["summary"]["total_messages"], 1);
                                assert_eq!(summary["examples"][0]["id"], 41);
                                assert_eq!(summary["examples"][0]["subject"], "deploy safely");
                            }
                            let inbox: serde_json::Value =
                                serde_json::from_str(&inbox.expect("product inbox"))
                                    .expect("inbox JSON");
                            assert_eq!(inbox.as_array().expect("inbox array").len(), 1);
                            assert_eq!(inbox[0]["id"], 41);
                            assert_eq!(inbox[0]["body_md"], "Writer-safe summary message");
                            let search: serde_json::Value =
                                serde_json::from_str(&search.expect("product search"))
                                    .expect("search JSON");
                            assert_eq!(search["result"].as_array().expect("search results").len(), 1);
                            assert_eq!(search["result"][0]["id"], 41);
                        });
                });
            },
        );
    }

    #[test]
    fn product_inbox_tool_uses_indexed_readers_and_preserves_delivery_contract() {
        use mcp_agent_mail_db::{queries, tracking};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("indexed-product-tool.sqlite3");
        let archive = temp.path().join("archive");
        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", database.display())),
                ("STORAGE_ROOT", &archive.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
                ("MESSAGING_SESSION_IDENTITY", "0"),
            ],
            || {
                Config::reset_cached();
                RuntimeBuilder::current_thread().build().unwrap().block_on(async {
                    let cx = Cx::current().expect("runtime product context");
                    let pool = seed_pool();
                    let mut projects = Vec::new();
                    for path in ["/indexed-product-first", "/indexed-product-second", "/indexed-product-foreign"] {
                        projects.push(queries::ensure_project(&cx, &pool, path).await.into_result().unwrap().id.unwrap());
                    }
                    let product = queries::ensure_product(&cx, &pool, None, Some("indexed-product-tool"))
                        .await.into_result().unwrap();
                    queries::link_product_to_projects(&cx, &pool, product.id.unwrap(), &projects[..2])
                        .await.into_result().unwrap();
                    let conn = pool.acquire(&cx).await.into_result().unwrap();
                    conn.execute_raw("BEGIN IMMEDIATE").unwrap();
                    for (offset, project) in projects.iter().enumerate() {
                        let sender = 10 + i64::try_from(offset).unwrap() * 10;
                        let viewer = sender + 1;
                        conn.execute_raw(&format!(
                            "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES \
                             ({sender},{project},'RedFox','test','test',0,7),({viewer},{project},'BlueLake','test','test',0,7)"
                        )).unwrap();
                        let id = 100 + i64::try_from(offset).unwrap() * 10;
                        conn.execute_raw(&format!(
                            "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts,importance,ack_required,recipients_json) VALUES \
                             ({id},{project},{sender},'direct','direct body',{id},'high',1,'{{\"to\":[\"BlueLake\"],\"bcc\":[\"PrivateViewer\"]}}'), \
                             ({},{project},{sender},'shared','shared body',{},'normal',0,'{{\"to\":[\"project:shared\"]}}'); \
                             INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) VALUES({id},{viewer},'bcc',8,9); \
                             INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) VALUES \
                             ({id},{project},'to',1),({},{project},'to',1); \
                             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) VALUES \
                             ({id},{viewer},88,99),({},{viewer},NULL,NULL)",
                            id+1,id+1,id+1,id+1
                        )).unwrap();
                    }
                    conn.execute_raw("COMMIT").unwrap();
                    drop(conn);
                    let ctx = McpContext::new(cx.clone(), 1);
                    let invoke = |bodies, urgent, since, limit| {
                        fetch_inbox_product(&ctx, "indexed-product-tool".into(), "bluelake".into(),
                            Some(limit), Some(urgent), Some(bodies), since)
                    };
                    // Warm normal read admission before observing the tool's actual query route.
                    invoke(false, false, None, 4).await.unwrap();
                    let tracker = Arc::new(tracking::QueryTracker::new());
                    tracker.enable(None);
                    let _tracking = tracking::set_active_tracker(Arc::clone(&tracker));
                    for bodies in [false, true] {
                        tracker.reset();
                        let response = invoke(bodies, false, None, 3).await.unwrap();
                        let rows: Vec<serde_json::Value> = serde_json::from_str(&response).unwrap();
                        assert_eq!(rows.iter().map(|row|row["id"].as_i64().unwrap()).collect::<Vec<_>>(), vec![111,110,101]);
                        assert!(rows.iter().all(|row| row.get("body_md").is_some() == bodies));
                        assert_eq!(rows[0]["via"], "project");
                        assert_eq!(rows[1]["kind"], "bcc");
                        assert_eq!(rows[1]["read_ts"], micros_to_iso(8));
                        assert_eq!(rows[1]["ack_ts"], micros_to_iso(9));
                        assert!(rows.iter().all(|row|row.get("bcc").is_none_or(|bcc|bcc.as_array().is_some_and(Vec::is_empty))));
                        assert!(!response.contains("PrivateViewer"));
                        if bodies {
                            assert_eq!(rows[0]["body_md"], "shared body");
                            assert_eq!(rows[1]["body_md"], "direct body");
                        }
                        let observations = tracker.snapshot();
                        assert!(observations.per_table.get("message_recipients").copied().unwrap_or(0)>0,
                            "the public tool must run the indexed recipient reader, not the old product join: {observations:?}");
                        assert!(observations.per_table.get("messages").copied().unwrap_or(0)>0,
                            "message hydration must use the indexed reader: {observations:?}");
                    }
                    let urgent: Vec<serde_json::Value> = serde_json::from_str(&invoke(true,true,None,10).await.unwrap()).unwrap();
                    assert_eq!(urgent.iter().map(|row|row["id"].as_i64().unwrap()).collect::<Vec<_>>(),vec![110,100]);
                    let since: Vec<serde_json::Value> = serde_json::from_str(&invoke(false,false,Some(micros_to_iso(110)),10).await.unwrap()).unwrap();
                    assert_eq!(since.iter().map(|row|row["id"].as_i64().unwrap()).collect::<Vec<_>>(),vec![111]);
                    let offset_since: Vec<serde_json::Value> = serde_json::from_str(
                        &invoke(false, false, Some("1970-01-01T01:00:00.000110+01:00".into()), 10)
                            .await.unwrap(),
                    ).unwrap();
                    assert_eq!(offset_since, since, "equivalent instants preserve the strict lower bound");
                    for invalid in ["", " ", "2026/03/09 12:00:00", "2026-02-30T00:00:00Z"] {
                        tracker.reset();
                        let error = invoke(true, false, Some(invalid.into()), 10)
                            .await.expect_err("invalid scope must not return linked-project messages");
                        let payload = error.data.expect("structured timestamp error");
                        assert_eq!(payload["error"]["type"], "INVALID_TIMESTAMP");
                        assert_eq!(payload["error"]["recoverable"], true);
                        assert_eq!(payload["error"]["data"]["provided"], invalid);
                        assert_eq!(tracker.snapshot().total, 0, "invalid scope must fail before product lookup");
                    }
                    let unfiltered: Vec<serde_json::Value> = serde_json::from_str(
                        &invoke(false, false, None, 10).await.unwrap(),
                    ).unwrap();
                    assert_eq!(unfiltered.iter().map(|row| row["id"].as_i64().unwrap()).collect::<Vec<_>>(), vec![111, 110, 101, 100]);
                    let conn=pool.acquire(&cx).await.into_result().unwrap();
                    let activity=conn.query_sync("SELECT last_active_ts FROM agents WHERE name='BlueLake'",&[]).unwrap();
                    assert!(activity.iter().all(|row|row.get_named::<i64>("last_active_ts").unwrap()==7));
                    let receipts=conn.query_sync("SELECT read_ts,ack_ts FROM project_mailbox_receipts WHERE message_id=111 AND agent_id=21",&[]).unwrap();
                    assert!(receipts[0].get_named::<Option<i64>>("read_ts").unwrap().is_none());
                    assert!(receipts[0].get_named::<Option<i64>>("ack_ts").unwrap().is_none());
                    drop(conn);
                });
                Config::reset_cached();
            },
        );
    }

    // -----------------------------------------------------------------------
    // collapse_whitespace
    // -----------------------------------------------------------------------

    #[test]
    fn collapse_whitespace_single_spaces() {
        assert_eq!(collapse_whitespace("hello world"), "hello world");
    }

    #[test]
    fn collapse_whitespace_multiple_spaces() {
        assert_eq!(collapse_whitespace("hello   world"), "hello world");
    }

    #[test]
    fn collapse_whitespace_tabs_and_newlines() {
        assert_eq!(collapse_whitespace("hello\t\n  world"), "hello world");
    }

    #[test]
    fn collapse_whitespace_leading_trailing() {
        assert_eq!(collapse_whitespace("  hello  "), "hello");
    }

    #[test]
    fn collapse_whitespace_empty() {
        assert_eq!(collapse_whitespace(""), "");
    }

    #[test]
    fn collapse_whitespace_only_spaces() {
        assert_eq!(collapse_whitespace("   "), "");
    }

    // -----------------------------------------------------------------------
    // is_hex_uid
    // -----------------------------------------------------------------------

    #[test]
    fn hex_uid_valid_8_chars() {
        assert!(is_hex_uid("abcdef12"));
    }

    #[test]
    fn hex_uid_valid_20_chars() {
        assert!(is_hex_uid("abcdef1234567890abcd"));
    }

    #[test]
    fn hex_uid_valid_64_chars() {
        assert!(is_hex_uid(&"a".repeat(64)));
    }

    #[test]
    fn hex_uid_too_short() {
        assert!(!is_hex_uid("abcdef1"));
    }

    #[test]
    fn hex_uid_too_long() {
        assert!(!is_hex_uid(&"a".repeat(65)));
    }

    #[test]
    fn hex_uid_empty() {
        assert!(!is_hex_uid(""));
    }

    #[test]
    fn hex_uid_non_hex_chars() {
        assert!(!is_hex_uid("abcdefgh12345678"));
    }

    #[test]
    fn hex_uid_with_whitespace_trimmed() {
        assert!(is_hex_uid("  abcdef12  "));
    }

    #[test]
    fn hex_uid_uppercase() {
        assert!(is_hex_uid("ABCDEF12"));
    }

    #[test]
    fn hex_uid_mixed_case() {
        assert!(is_hex_uid("AbCdEf12"));
    }

    // -----------------------------------------------------------------------
    // generate_product_uid
    // -----------------------------------------------------------------------

    #[test]
    fn product_uid_is_32_chars() {
        let uid = generate_product_uid(1_000_000);
        assert_eq!(uid.len(), 32);
    }

    #[test]
    fn product_uid_is_hex() {
        let uid = generate_product_uid(1_000_000);
        assert!(uid.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn product_uid_is_lowercase() {
        let uid = generate_product_uid(1_000_000);
        assert_eq!(uid, uid.to_ascii_lowercase());
    }

    #[test]
    fn product_uid_unique() {
        let a = generate_product_uid(1_000_000);
        let b = generate_product_uid(1_000_000);
        assert_ne!(a, b, "sequential UIDs should differ (counter increments)");
    }

    #[test]
    fn product_uid_different_timestamps() {
        let a = generate_product_uid(1_000_000);
        let b = generate_product_uid(2_000_000);
        assert_ne!(a, b);
    }

    #[test]
    fn product_uid_zero_timestamp() {
        let uid = generate_product_uid(0);
        assert_eq!(uid.len(), 32);
        assert!(uid.chars().all(|c| c.is_ascii_hexdigit()));
    }

    // -----------------------------------------------------------------------
    // worktrees_required
    // -----------------------------------------------------------------------

    #[test]
    fn worktrees_error_is_feature_disabled() {
        let err = worktrees_required();
        let msg = err.to_string();
        assert!(msg.contains("disabled") || msg.contains("FEATURE_DISABLED"));
    }

    // -----------------------------------------------------------------------
    // worktrees_required error details (br-3h13.4.7)
    // -----------------------------------------------------------------------

    #[test]
    fn worktrees_required_mentions_env_var() {
        let err = worktrees_required();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("WORKTREES_ENABLED"),
            "error should mention WORKTREES_ENABLED: {msg}"
        );
    }

    #[test]
    fn worktrees_required_mentions_product_bus() {
        let err = worktrees_required();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("Product Bus"),
            "error should mention Product Bus: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // ProductResponse serde (br-3h13.4.7)
    // -----------------------------------------------------------------------

    #[test]
    fn product_response_round_trip() {
        let resp = ProductResponse {
            id: 42,
            product_uid: "abc123def456".to_string(),
            name: "Test Product".to_string(),
            created_at: "2026-02-12T12:00:00Z".to_string(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: ProductResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, 42);
        assert_eq!(parsed.product_uid, "abc123def456");
        assert_eq!(parsed.name, "Test Product");
        assert!(parsed.created_at.contains("2026"));
    }

    // -----------------------------------------------------------------------
    // ProductSummary and ProjectSummary serde (br-3h13.4.7)
    // -----------------------------------------------------------------------

    #[test]
    fn product_summary_serde() {
        let summary = ProductSummary {
            id: 1,
            product_uid: "uid123".to_string(),
            name: "My Product".to_string(),
        };
        let json = serde_json::to_string(&summary).unwrap();
        let parsed: ProductSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, 1);
        assert_eq!(parsed.product_uid, "uid123");
        assert_eq!(parsed.name, "My Product");
    }

    #[test]
    fn project_summary_serde() {
        let summary = ProjectSummary {
            id: 5,
            slug: "my-project".to_string(),
            human_key: "/data/projects/my-project".to_string(),
        };
        let json = serde_json::to_string(&summary).unwrap();
        let parsed: ProjectSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, 5);
        assert_eq!(parsed.slug, "my-project");
        assert!(parsed.human_key.contains("/data/projects"));
    }

    // -----------------------------------------------------------------------
    // ProductsLinkResponse serde (br-3h13.4.7)
    // -----------------------------------------------------------------------

    #[test]
    fn products_link_response_serde() {
        let resp = ProductsLinkResponse {
            product: ProductSummary {
                id: 1,
                product_uid: "prod123".to_string(),
                name: "Product A".to_string(),
            },
            project: ProjectSummary {
                id: 2,
                slug: "proj-a".to_string(),
                human_key: "/path/to/proj-a".to_string(),
            },
            linked: true,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: ProductsLinkResponse = serde_json::from_str(&json).unwrap();
        assert!(parsed.linked);
        assert_eq!(parsed.product.product_uid, "prod123");
        assert_eq!(parsed.project.slug, "proj-a");
    }

    #[test]
    fn products_link_response_not_linked() {
        let resp = ProductsLinkResponse {
            product: ProductSummary {
                id: 1,
                product_uid: "uid".to_string(),
                name: "name".to_string(),
            },
            project: ProjectSummary {
                id: 2,
                slug: "slug".to_string(),
                human_key: "/path".to_string(),
            },
            linked: false,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: ProductsLinkResponse = serde_json::from_str(&json).unwrap();
        assert!(!parsed.linked);
    }

    // -----------------------------------------------------------------------
    // ProductSearchItem and ProductSearchResponse serde (br-3h13.4.7)
    // -----------------------------------------------------------------------

    #[test]
    fn product_search_item_serde() {
        let item = ProductSearchItem {
            id: 100,
            subject: "Test message".to_string(),
            importance: "high".to_string(),
            ack_required: 1,
            created_ts: Some("2026-02-12T10:00:00Z".to_string()),
            thread_id: Some("br-123".to_string()),
            topic: Some("br-abc.1".to_string()),
            from: "GoldFox".to_string(),
            project_id: 5,
            body_md: None,
        };
        let json = serde_json::to_string(&item).unwrap();
        let parsed: ProductSearchItem = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, 100);
        assert_eq!(parsed.subject, "Test message");
        assert_eq!(parsed.importance, "high");
        assert_eq!(parsed.ack_required, 1);
        assert_eq!(parsed.thread_id, Some("br-123".to_string()));
        assert_eq!(parsed.topic.as_deref(), Some("br-abc.1"));
        assert_eq!(parsed.from, "GoldFox");
        assert_eq!(parsed.project_id, 5);
        assert!(parsed.body_md.is_none());
        // Default serialization MUST omit body_md to keep result lists cheap.
        assert!(!json.contains("body_md"));
    }

    #[test]
    fn product_search_item_nullable_fields() {
        let item = ProductSearchItem {
            id: 1,
            subject: "Msg".to_string(),
            importance: "normal".to_string(),
            ack_required: 0,
            created_ts: None,
            thread_id: None,
            topic: None,
            from: "Agent".to_string(),
            project_id: 1,
            body_md: None,
        };
        let json = serde_json::to_string(&item).unwrap();
        let parsed: ProductSearchItem = serde_json::from_str(&json).unwrap();
        assert!(parsed.created_ts.is_none());
        assert!(parsed.thread_id.is_none());
    }

    #[test]
    fn product_search_item_includes_body_md_when_populated() {
        let item = ProductSearchItem {
            id: 7,
            subject: "Body test".to_string(),
            importance: "normal".to_string(),
            ack_required: 0,
            created_ts: None,
            thread_id: None,
            topic: None,
            from: "Agent".to_string(),
            project_id: 1,
            body_md: Some("body contents".to_string()),
        };
        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("\"body_md\":\"body contents\""));
        let parsed: ProductSearchItem = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.body_md.as_deref(), Some("body contents"));
    }

    #[test]
    fn product_search_response_empty() {
        let resp = ProductSearchResponse {
            result: Vec::new(),
            assistance: None,
            next_cursor: None,
            diagnostics: None,
            partial_failures: Vec::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: ProductSearchResponse = serde_json::from_str(&json).unwrap();
        assert!(parsed.result.is_empty());
    }

    #[test]
    fn product_search_response_with_items() {
        let resp = ProductSearchResponse {
            result: vec![
                ProductSearchItem {
                    id: 1,
                    subject: "First".to_string(),
                    importance: "high".to_string(),
                    ack_required: 1,
                    created_ts: None,
                    thread_id: None,
                    topic: None,
                    from: "A".to_string(),
                    project_id: 1,
                    body_md: None,
                },
                ProductSearchItem {
                    id: 2,
                    subject: "Second".to_string(),
                    importance: "low".to_string(),
                    ack_required: 0,
                    created_ts: None,
                    thread_id: None,
                    topic: None,
                    from: "B".to_string(),
                    project_id: 2,
                    body_md: None,
                },
            ],
            assistance: None,
            next_cursor: None,
            diagnostics: None,
            partial_failures: Vec::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: ProductSearchResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.result.len(), 2);
        assert_eq!(parsed.result[0].subject, "First");
        assert_eq!(parsed.result[1].subject, "Second");
    }

    #[test]
    fn product_search_response_serializes_cursor_when_present() {
        let resp = ProductSearchResponse {
            result: Vec::new(),
            assistance: None,
            next_cursor: Some("cursor-1".to_string()),
            diagnostics: None,
            partial_failures: Vec::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"next_cursor\":\"cursor-1\""));
        let parsed: ProductSearchResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.next_cursor.as_deref(), Some("cursor-1"));
    }

    #[test]
    fn product_search_response_serializes_budget_diagnostics_when_present() {
        let resp = ProductSearchResponse {
            result: Vec::new(),
            assistance: None,
            next_cursor: Some("cursor-2".to_string()),
            diagnostics: Some(crate::search::SearchDiagnostics {
                degraded: true,
                fallback_mode: Some("product_sql_budget_governor".to_string()),
                budget_tier: Some("critical".to_string()),
                budget_remaining_ms: Some(0),
                budget_exhausted: Some(true),
                remediation_hints: vec![
                    "Continue with `next_cursor` or narrow product filters to stay within budget."
                        .to_string(),
                ],
                ..Default::default()
            }),
            partial_failures: Vec::new(),
        };

        let json = serde_json::to_string(&resp).unwrap();

        assert!(json.contains("\"next_cursor\":\"cursor-2\""));
        assert!(json.contains("\"diagnostics\""));
        assert!(json.contains("\"product_sql_budget_governor\""));
        let parsed: ProductSearchResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed
                .diagnostics
                .as_ref()
                .and_then(|diag| diag.budget_tier.as_deref()),
            Some("critical")
        );
    }

    #[test]
    fn product_search_diagnostics_include_search_index_health() {
        let health = mcp_agent_mail_db::search_service::LexicalBackfillHealth {
            state: "partial".to_string(),
            db_identity: "/tmp/mail.sqlite3".to_string(),
            index_dir: "/tmp/search_index".to_string(),
            indexed_messages: 2,
            source_messages: Some(5),
            skipped_messages: 3,
            last_backfill_at_micros: Some(123_456),
            rebuild_in_progress: false,
            active_db_identity: None,
            stale_reason: Some("indexed message count 2 differs from source count 5".to_string()),
            safe_remediation: Some(
                "Run `am robot search <query>` to refresh Search V3 lexical backfill".to_string(),
            ),
        };

        let diagnostics = merge_product_search_diagnostics(None, &[], &health)
            .expect("partial search index should produce product search diagnostics");

        assert!(diagnostics.degraded);
        assert_eq!(
            diagnostics.fallback_mode.as_deref(),
            Some("search_index_partial")
        );
        assert_eq!(diagnostics.search_index_state.as_deref(), Some("partial"));
        assert_eq!(
            diagnostics.search_index_reason.as_deref(),
            Some("indexed message count 2 differs from source count 5")
        );
    }

    #[test]
    fn product_search_diagnostics_merge_partial_failures_and_index_health() {
        let partial_failures = vec![ProductPartialFailure {
            project_id: 999,
            reason_code: "linked_project_missing".to_string(),
            reason: "product_project_links references a project id with no projects row"
                .to_string(),
            remediation_command: "am doctor reconstruct".to_string(),
        }];
        let health = mcp_agent_mail_db::search_service::LexicalBackfillHealth {
            state: "stale".to_string(),
            db_identity: "/tmp/current.sqlite3".to_string(),
            index_dir: "/tmp/search_index".to_string(),
            indexed_messages: 10,
            source_messages: Some(10),
            skipped_messages: 0,
            last_backfill_at_micros: Some(123_456),
            rebuild_in_progress: false,
            active_db_identity: Some("/tmp/other.sqlite3".to_string()),
            stale_reason: Some(
                "process-global lexical bridge is active for a different database".to_string(),
            ),
            safe_remediation: Some(
                "Run `am robot search <query>` to refresh Search V3 lexical backfill".to_string(),
            ),
        };

        let diagnostics = merge_product_search_diagnostics(None, &partial_failures, &health)
            .expect("partial failure plus stale index should produce diagnostics");

        assert!(diagnostics.degraded);
        assert_eq!(
            diagnostics.fallback_mode.as_deref(),
            Some("product_partial_failure")
        );
        assert_eq!(diagnostics.search_index_state.as_deref(), Some("stale"));
        assert!(
            diagnostics
                .remediation_hints
                .iter()
                .any(|hint| hint.contains("product search")),
            "product-specific remediation should be preserved: {diagnostics:?}"
        );
        assert!(
            diagnostics
                .remediation_hints
                .iter()
                .any(|hint| hint.contains("am robot search <query>")),
            "index remediation should be preserved: {diagnostics:?}"
        );
    }

    #[test]
    fn fetch_inbox_product_limit_must_be_positive() {
        let err = parse_fetch_inbox_product_limit(Some(0)).expect_err("zero limit should fail");
        assert!(err.to_string().contains("limit must be at least 1"));

        let err =
            parse_fetch_inbox_product_limit(Some(-5)).expect_err("negative limit should fail");
        assert!(err.to_string().contains("limit must be at least 1"));
    }

    #[test]
    fn fetch_inbox_product_limit_caps_large_values() {
        assert_eq!(
            parse_fetch_inbox_product_limit(Some(5_000)).expect("large limit should cap"),
            1000
        );
    }

    #[test]
    fn product_search_limit_defaults_for_non_positive_inputs() {
        assert_eq!(parse_product_search_limit(None), 20);
        assert_eq!(parse_product_search_limit(Some(0)), 20);
        assert_eq!(parse_product_search_limit(Some(-5)), 20);
    }

    #[test]
    fn product_search_limit_caps_large_values() {
        assert_eq!(parse_product_search_limit(Some(5_000)), 1000);
    }

    #[test]
    fn search_messages_product_blank_query_still_validates_product_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-search-missing.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::for_testing();
                    let ctx = McpContext::new(cx.clone(), 1);
                    // Bootstrap an empty mailbox first: since GH#198 the read
                    // path never creates the database file, so without this
                    // the tool reports a connection error instead of reaching
                    // product-key validation (which is what this test is
                    // actually about). The file is only created on the first
                    // connection acquire, so touch one; the lease then drops.
                    let seed = seed_pool();
                    match seed.acquire(&cx).await {
                        asupersync::Outcome::Ok(conn) => drop(conn),
                        _ => panic!("seed acquire failed"),
                    }
                    drop(seed);
                    let err = search_messages_product(
                        &ctx,
                        "missing-product".to_string(),
                        "   ".to_string(),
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
                    .expect_err("missing product should be reported before empty query");
                    let message = format!("{err:?}");
                    assert!(
                        message.contains("Product not found: missing-product")
                            || message.contains("NOT_FOUND"),
                        "expected missing-product error, got: {message}"
                    );
                });
            },
        );
    }

    #[test]
    fn ensure_product_repeats_cleanly_and_product_search_stays_in_the_product() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-scope.sqlite3");
        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime installs product context");
                    let ctx = McpContext::new(cx.clone(), 1);
                    // The key is neither a uid nor the stored name.
                    let ensure = || {
                        ensure_product(
                            &ctx,
                            Some("core-suite".to_string()),
                            Some("Core Suite".to_string()),
                        )
                    };
                    let first: ProductResponse =
                        serde_json::from_str(&ensure().await.expect("first ensure"))
                            .expect("product JSON");
                    let again: ProductResponse =
                        serde_json::from_str(&ensure().await.expect("repeat ensure"))
                            .expect("product JSON");
                    assert_eq!(again.id, first.id, "a repeat call returns the product");

                    let pool = seed_pool();
                    let project = |key: &'static str| {
                        let pool = pool.clone();
                        let cx = cx.clone();
                        async move {
                            match mcp_agent_mail_db::queries::ensure_project(&cx, &pool, key).await
                            {
                                Outcome::Ok(project) => project,
                                other => panic!("ensure {key} failed: {other:?}"),
                            }
                        }
                    };
                    let inside = project("/product-scope-inside").await;
                    let outside = project("/product-scope-outside").await;
                    if let Outcome::Err(error) =
                        mcp_agent_mail_db::queries::link_product_to_projects(
                            &cx,
                            &pool,
                            first.id,
                            &[inside.id.unwrap_or(0)],
                        )
                        .await
                    {
                        panic!("link failed: {error}");
                    }
                    let err = search_product_within(&ctx, &first.product_uid, &outside.slug)
                        .await
                        .expect_err("a project outside the product is refused");
                    assert_eq!(
                        crate::tool_util::tool_error_code(&err),
                        Some("INVALID_ARGUMENT")
                    );
                    search_product_within(&ctx, &first.product_uid, &inside.slug)
                        .await
                        .expect("a linked project narrows the search");
                });
            },
        );
    }

    #[test]
    fn ensure_product_keeps_explicit_uid_bound_to_its_own_name() {
        let temp = tempfile::tempdir().unwrap();
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-identity.sqlite3");
        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let runtime = RuntimeBuilder::current_thread().build().unwrap();
                runtime.block_on(async {
                    let cx = Cx::current().unwrap();
                    let ctx = McpContext::new(cx.clone(), 1);
                    let first: ProductResponse = serde_json::from_str(
                        &ensure_product(
                            &ctx,
                            Some("abcdef1234".to_string()),
                            Some("My Product".to_string()),
                        )
                        .await
                        .unwrap(),
                    )
                    .unwrap();
                    for (uid, name) in [
                        ("fedcba4321", "My Product"),
                        ("abcdef1234", "Different Product"),
                    ] {
                        let error =
                            ensure_product(&ctx, Some(uid.to_string()), Some(name.to_string()))
                                .await
                                .expect_err("conflicting uid/name must never select another scope");
                        assert_eq!(
                            crate::tool_util::tool_error_code(&error),
                            Some("INVALID_ARGUMENT")
                        );
                    }
                    let again: ProductResponse = serde_json::from_str(
                        &ensure_product(&ctx, Some("ABCDEF1234".to_string()), None)
                            .await
                            .unwrap(),
                    )
                    .unwrap();
                    assert_eq!(again.id, first.id);
                    assert_eq!(again.name, "My Product");
                    let pool = seed_pool();
                    assert!(matches!(
                        mcp_agent_mail_db::queries::get_product_by_uid(&cx, &pool, "fedcba4321")
                            .await,
                        Outcome::Err(DbError::NotFound { .. })
                    ));
                });
            },
        );
    }

    /// `search_messages_product` for "deploy", narrowed to project `slug`.
    async fn search_product_within(
        ctx: &McpContext,
        product_uid: &str,
        slug: &str,
    ) -> McpResult<String> {
        search_messages_product(
            ctx,
            product_uid.to_string(),
            "deploy".to_string(),
            None,
            None,
            Some(slug.to_string()),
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
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[test]
    fn search_messages_product_reports_orphaned_linked_project() {
        use mcp_agent_mail_db::sqlmodel::Value;

        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-search-orphaned-link.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime installs product search context");
                    let pool = seed_pool();

                    let healthy_project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/product-search-healthy",
                    )
                    .await
                    {
                        Outcome::Ok(project) => project,
                        other => panic!("ensure healthy project failed: {other:?}"),
                    };
                    let sender = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        "BlueLake",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register sender failed: {other:?}"),
                    };
                    let recipient = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        "RedPeak",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register recipient failed: {other:?}"),
                    };
                    let product = match mcp_agent_mail_db::queries::ensure_product(
                        &cx,
                        &pool,
                        None,
                        Some("prod-search-orphaned-link"),
                    )
                    .await
                    {
                        Outcome::Ok(product) => product,
                        other => panic!("ensure product failed: {other:?}"),
                    };
                    match mcp_agent_mail_db::queries::link_product_to_projects(
                        &cx,
                        &pool,
                        product.id.unwrap_or(0),
                        &[healthy_project.id.unwrap_or(0)],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("link healthy product project failed: {other:?}"),
                    }

                    let direct =
                        mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
                            .expect("open direct fixture db");
                    direct
                        .execute_raw("PRAGMA foreign_keys = OFF")
                        .expect("disable foreign keys for orphaned product link fixture");
                    // 8b32425d refuses a link to a project that does not exist,
                    // so make the orphan the way a legacy mailbox has one: link
                    // the project, then lose it.
                    direct
                        .execute_sync(
                            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (?, ?, ?, ?)",
                            &[
                                Value::BigInt(999),
                                Value::Text("removed-project-999".to_string()),
                                Value::Text("/removed-project-999".to_string()),
                                Value::BigInt(mcp_agent_mail_db::now_micros()),
                            ],
                        )
                        .expect("insert the project the orphaned link will name");
                    direct
                        .execute_sync(
                            "INSERT INTO product_project_links (product_id, project_id, created_at) VALUES (?, ?, ?)",
                            &[
                                Value::BigInt(product.id.unwrap_or(0)),
                                Value::BigInt(999),
                                Value::BigInt(mcp_agent_mail_db::now_micros()),
                            ],
                        )
                        .expect("insert orphaned product project link");
                    direct
                        .execute_sync("DELETE FROM projects WHERE id = ?", &[Value::BigInt(999)])
                        .expect("remove the linked project");
                    drop(direct);

                    match mcp_agent_mail_db::queries::create_message_with_recipients(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        sender.id.unwrap_or(0),
                        "Healthy project needle",
                        "search body from healthy linked project",
                        Some("PRODUCT-SEARCH-ORPHANED"),
                        "normal",
                        false,
                        "[]",
                        &[(recipient.id.unwrap_or(0), "to")],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("create healthy message failed: {other:?}"),
                    }

                    let ctx = McpContext::new(cx.clone(), 1);
                    let response = search_messages_product(
                        &ctx,
                        "prod-search-orphaned-link".to_string(),
                        "needle".to_string(),
                        Some(10),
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
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(true),
                    )
                    .await
                    .expect("search_messages_product should keep healthy linked results");
                    let value: serde_json::Value =
                        serde_json::from_str(&response).expect("parse product search json");
                    let results = value["result"].as_array().expect("result array");
                    assert_eq!(results.len(), 1, "expected healthy result: {value}");
                    assert_eq!(results[0]["subject"], "Healthy project needle");
                    assert_eq!(
                        results[0]["project_id"].as_i64(),
                        healthy_project.id
                    );
                    assert!(
                        results[0]["body_md"]
                            .as_str()
                            .is_some_and(|body| body.contains("healthy linked project")),
                        "expected body from healthy project: {value}"
                    );

                    let partial_failures = value["partial_failures"]
                        .as_array()
                        .expect("partial failures array");
                    assert_eq!(partial_failures.len(), 1);
                    assert_eq!(partial_failures[0]["project_id"].as_i64(), Some(999));
                    assert_eq!(
                        partial_failures[0]["reason_code"].as_str(),
                        Some("linked_project_missing")
                    );
                    assert_eq!(
                        partial_failures[0]["remediation_command"].as_str(),
                        Some("am doctor reconstruct")
                    );
                    assert_eq!(value["diagnostics"]["degraded"].as_bool(), Some(true));

                    let blank_response = search_messages_product(
                        &ctx,
                        "prod-search-orphaned-link".to_string(),
                        "   ".to_string(),
                        Some(10),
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
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(false),
                    )
                    .await
                    .expect("blank product search should still report product diagnostics");
                    let blank_value: serde_json::Value =
                        serde_json::from_str(&blank_response).expect("parse blank search json");
                    assert_eq!(
                        blank_value["result"].as_array().map(Vec::len),
                        Some(0)
                    );
                    let blank_partial_failures = blank_value["partial_failures"]
                        .as_array()
                        .expect("blank query partial failures array");
                    assert_eq!(blank_partial_failures.len(), 1);
                    assert_eq!(
                        blank_partial_failures[0]["project_id"].as_i64(),
                        Some(999)
                    );
                    assert_eq!(
                        blank_value["diagnostics"]["degraded"].as_bool(),
                        Some(true)
                    );
                });
            },
        );
    }

    #[test]
    fn fetch_inbox_product_since_ts_preserves_valid_instants_and_rejects_invalid_filters() {
        assert_eq!(parse_product_since_ts(None).unwrap(), None);
        for valid in [
            "1970-01-01T00:00:00.000110Z",
            "1970-01-01T01:00:00.000110+01:00",
        ] {
            assert_eq!(parse_product_since_ts(Some(valid)).unwrap(), Some(110));
        }
        for invalid in ["", " ", "2026/03/09 12:00:00", "2026-02-30T00:00:00Z"] {
            let error = parse_product_since_ts(Some(invalid))
                .expect_err("a supplied malformed timestamp cannot remove the time filter");
            let payload = error.data.expect("structured timestamp error");
            assert_eq!(payload["error"]["type"], "INVALID_TIMESTAMP");
            assert_eq!(payload["error"]["recoverable"], true);
            assert_eq!(payload["error"]["data"]["provided"], invalid);
        }
    }

    #[test]
    fn fetch_inbox_product_rejects_invalid_scope_before_missing_mailbox_admission() {
        let temp = tempfile::tempdir().expect("private test root");
        let database = temp.path().join("uncreated-db").join("mail.sqlite3");
        let archive = temp.path().join("uncreated-archive");
        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", database.display())),
                ("STORAGE_ROOT", &archive.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                RuntimeBuilder::current_thread()
                    .build()
                    .expect("runtime")
                    .block_on(async {
                        let ctx = McpContext::new(Cx::current().expect("runtime context"), 1);
                        for invalid in ["", "2026/03/09 12:00:00"] {
                            let error = fetch_inbox_product(
                                &ctx,
                                "missing-product".into(),
                                "BlueLake".into(),
                                Some(10),
                                Some(false),
                                Some(true),
                                Some(invalid.into()),
                            )
                            .await
                            .expect_err("invalid scope must win over missing mailbox and product");
                            let payload = error.data.expect("structured timestamp error");
                            assert_eq!(payload["error"]["type"], "INVALID_TIMESTAMP");
                            assert_eq!(payload["error"]["data"]["provided"], invalid);
                        }
                    });
                Config::reset_cached();
            },
        );
        assert!(
            !database.exists(),
            "invalid input must not bootstrap a database"
        );
        assert!(
            !archive.exists(),
            "invalid input must not initialize an archive"
        );
        assert!(
            std::fs::read_dir(temp.path())
                .expect("private test root")
                .next()
                .is_none(),
            "invalid input must leave no mailbox directories or recovery artifacts"
        );
    }

    #[test]
    fn summarize_thread_product_limit_must_be_positive() {
        let err =
            parse_product_thread_limit(Some(0)).expect_err("zero per_thread_limit should fail");
        assert!(
            err.to_string()
                .contains("per_thread_limit must be at least 1")
        );

        let err = parse_product_thread_limit(Some(-5))
            .expect_err("negative per_thread_limit should fail");
        assert!(
            err.to_string()
                .contains("per_thread_limit must be at least 1")
        );
    }

    #[test]
    fn summarize_thread_product_positive_limit_is_accepted() {
        assert_eq!(
            parse_product_thread_limit(Some(7)).expect("positive limit should pass"),
            7
        );
    }

    #[test]
    fn summarize_thread_product_limit_caps_large_values() {
        assert_eq!(
            parse_product_thread_limit(Some(5_000)).expect("large limit should cap"),
            1000
        );
    }

    fn make_thread_row(id: i64, created_ts: i64, subject: &str) -> ThreadMessageRow {
        ThreadMessageRow {
            id,
            project_id: 1,
            sender_id: 1,
            thread_id: Some("PRODUCT-LIMIT-1".to_string()),
            topic: None,
            subject: subject.to_string(),
            body_md: format!("- {subject} point"),
            importance: "normal".to_string(),
            ack_required: 0,
            created_ts,
            recipients: "[]".to_string(),
            attachments: "[]".to_string(),
            from: "BlueLake".to_string(),
        }
    }

    #[test]
    fn product_thread_row_pruning_keeps_latest_messages_chronologically() {
        let mut rows = vec![
            make_thread_row(1, 1_000, "oldest"),
            make_thread_row(2, 4_000, "latest"),
            make_thread_row(3, 2_000, "middle"),
        ];

        prune_product_thread_rows_to_limit(&mut rows, 2);

        assert_eq!(
            rows.iter()
                .map(|row| row.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["middle", "latest"]
        );
    }

    #[test]
    fn summarize_thread_product_applies_limit_after_merging_projects() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-thread-limit.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime installs product thread limit context");
                    let pool = seed_pool();

                    let first_project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/product-thread-limit-first",
                    )
                    .await
                    {
                        Outcome::Ok(project) => project,
                        other => panic!("ensure first project failed: {other:?}"),
                    };
                    let second_project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/product-thread-limit-second",
                    )
                    .await
                    {
                        Outcome::Ok(project) => project,
                        other => panic!("ensure second project failed: {other:?}"),
                    };

                    let first_sender = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        first_project.id.unwrap_or(0),
                        "BlueLake",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register first sender failed: {other:?}"),
                    };
                    let first_recipient = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        first_project.id.unwrap_or(0),
                        "RedPeak",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register first recipient failed: {other:?}"),
                    };
                    let second_sender = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        second_project.id.unwrap_or(0),
                        "GoldRiver",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register second sender failed: {other:?}"),
                    };
                    let second_recipient = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        second_project.id.unwrap_or(0),
                        "SilverStone",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register second recipient failed: {other:?}"),
                    };

                    let product = match mcp_agent_mail_db::queries::ensure_product(
                        &cx,
                        &pool,
                        None,
                        Some("prod-thread-limit"),
                    )
                    .await
                    {
                        Outcome::Ok(product) => product,
                        other => panic!("ensure product failed: {other:?}"),
                    };
                    match mcp_agent_mail_db::queries::link_product_to_projects(
                        &cx,
                        &pool,
                        product.id.unwrap_or(0),
                        &[
                            first_project.id.unwrap_or(0),
                            second_project.id.unwrap_or(0),
                        ],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("link_product_to_projects failed: {other:?}"),
                    }

                    let mut created_messages = Vec::new();
                    for (project_id, sender_id, recipient_id, subject, body, created_ts) in [
                        (
                            first_project.id.unwrap_or(0),
                            first_sender.id.unwrap_or(0),
                            first_recipient.id.unwrap_or(0),
                            "first old",
                            "- first old point",
                            1_000_i64,
                        ),
                        (
                            second_project.id.unwrap_or(0),
                            second_sender.id.unwrap_or(0),
                            second_recipient.id.unwrap_or(0),
                            "second middle",
                            "- second middle point",
                            2_000_i64,
                        ),
                        (
                            second_project.id.unwrap_or(0),
                            second_sender.id.unwrap_or(0),
                            second_recipient.id.unwrap_or(0),
                            "second latest",
                            "- second latest point",
                            3_000_i64,
                        ),
                        (
                            first_project.id.unwrap_or(0),
                            first_sender.id.unwrap_or(0),
                            first_recipient.id.unwrap_or(0),
                            "first latest",
                            "- first latest point",
                            4_000_i64,
                        ),
                    ] {
                        let message =
                            match mcp_agent_mail_db::queries::create_message_with_recipients(
                                &cx,
                                &pool,
                                project_id,
                                sender_id,
                                subject,
                                body,
                                Some("PRODUCT-LIMIT-1"),
                                "normal",
                                false,
                                "[]",
                                &[(recipient_id, "to")],
                            )
                            .await
                            {
                                Outcome::Ok(message) => message,
                                other => panic!("create message failed: {other:?}"),
                            };
                        created_messages.push((message.id.unwrap_or(0), created_ts));
                    }

                    let conn = match pool.acquire(&cx).await {
                        Outcome::Ok(conn) => conn,
                        Outcome::Err(err) => panic!("acquire failed: {err}"),
                        Outcome::Cancelled(_) => panic!("acquire cancelled"),
                        Outcome::Panicked(panic) => {
                            panic!("acquire panicked: {}", panic.message())
                        }
                    };
                    for (message_id, created_ts) in created_messages {
                        conn.execute_sync(
                            "UPDATE messages SET created_ts = ? WHERE id = ?",
                            &[
                                mcp_agent_mail_db::sqlmodel::Value::BigInt(created_ts),
                                mcp_agent_mail_db::sqlmodel::Value::BigInt(message_id),
                            ],
                        )
                        .expect("set message created_ts");
                    }
                    drop(conn);

                    let ctx = McpContext::new(cx.clone(), 1);
                    let response = summarize_thread_product(
                        &ctx,
                        "prod-thread-limit".to_string(),
                        "PRODUCT-LIMIT-1".to_string(),
                        Some(true),
                        Some(false),
                        None,
                        Some(2),
                    )
                    .await
                    .expect("summarize_thread_product should succeed");
                    let parsed: crate::search::SingleThreadResponse =
                        serde_json::from_str(&response).expect("parse product summary");

                    assert_eq!(parsed.summary.total_messages, 2);
                    assert_eq!(
                        parsed.summary.key_points,
                        vec![
                            "second latest point".to_string(),
                            "first latest point".to_string()
                        ]
                    );
                    assert_eq!(parsed.examples.len(), 2);
                    assert_eq!(parsed.examples[0].subject, "second latest");
                    assert_eq!(parsed.examples[1].subject, "first latest");
                });
            },
        );
    }

    #[test]
    fn summarize_thread_product_reports_orphaned_linked_project() {
        use mcp_agent_mail_db::sqlmodel::Value;

        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-summary-orphaned-link.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime installs product thread context");
                    let pool = seed_pool();

                    let healthy_project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/product-summary-healthy",
                    )
                    .await
                    {
                        Outcome::Ok(project) => project,
                        other => panic!("ensure healthy project failed: {other:?}"),
                    };
                    let sender = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        "BlueLake",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register sender failed: {other:?}"),
                    };
                    let recipient = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        "RedPeak",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register recipient failed: {other:?}"),
                    };
                    let product = match mcp_agent_mail_db::queries::ensure_product(
                        &cx,
                        &pool,
                        None,
                        Some("prod-summary-orphaned-link"),
                    )
                    .await
                    {
                        Outcome::Ok(product) => product,
                        other => panic!("ensure product failed: {other:?}"),
                    };
                    match mcp_agent_mail_db::queries::link_product_to_projects(
                        &cx,
                        &pool,
                        product.id.unwrap_or(0),
                        &[healthy_project.id.unwrap_or(0)],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("link healthy product project failed: {other:?}"),
                    }

                    let direct =
                        mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
                            .expect("open direct fixture db");
                    direct
                        .execute_raw("PRAGMA foreign_keys = OFF")
                        .expect("disable foreign keys for orphaned product link fixture");
                    // 8b32425d refuses a link to a project that does not exist,
                    // so make the orphan the way a legacy mailbox has one: link
                    // the project, then lose it.
                    direct
                        .execute_sync(
                            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (?, ?, ?, ?)",
                            &[
                                Value::BigInt(1_001),
                                Value::Text("removed-project-1001".to_string()),
                                Value::Text("/removed-project-1001".to_string()),
                                Value::BigInt(mcp_agent_mail_db::now_micros()),
                            ],
                        )
                        .expect("insert the project the orphaned link will name");
                    direct
                        .execute_sync(
                            "INSERT INTO product_project_links (product_id, project_id, created_at) VALUES (?, ?, ?)",
                            &[
                                Value::BigInt(product.id.unwrap_or(0)),
                                Value::BigInt(1_001),
                                Value::BigInt(mcp_agent_mail_db::now_micros()),
                            ],
                        )
                        .expect("insert orphaned product project link");
                    direct
                        .execute_sync("DELETE FROM projects WHERE id = ?", &[Value::BigInt(1_001)])
                        .expect("remove the linked project");
                    drop(direct);

                    match mcp_agent_mail_db::queries::create_message_with_recipients(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        sender.id.unwrap_or(0),
                        "Healthy project summary",
                        "- healthy summary point",
                        Some("PRODUCT-SUMMARY-ORPHANED"),
                        "normal",
                        false,
                        "[]",
                        &[(recipient.id.unwrap_or(0), "to")],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("create healthy message failed: {other:?}"),
                    }

                    let ctx = McpContext::new(cx.clone(), 1);
                    let response = summarize_thread_product(
                        &ctx,
                        "prod-summary-orphaned-link".to_string(),
                        "PRODUCT-SUMMARY-ORPHANED".to_string(),
                        Some(true),
                        Some(false),
                        None,
                        Some(10),
                    )
                    .await
                    .expect("summarize_thread_product should keep healthy linked results");
                    let value: serde_json::Value =
                        serde_json::from_str(&response).expect("parse product summary json");

                    assert_eq!(
                        value["thread_id"].as_str(),
                        Some("PRODUCT-SUMMARY-ORPHANED")
                    );
                    assert_eq!(value["summary"]["total_messages"].as_i64(), Some(1));
                    assert_eq!(
                        value["summary"]["key_points"]
                            .as_array()
                            .and_then(|points| points.first())
                            .and_then(serde_json::Value::as_str),
                        Some("healthy summary point")
                    );
                    assert_eq!(value["examples"].as_array().map(Vec::len), Some(1));
                    assert_eq!(value["examples"][0]["subject"], "Healthy project summary");

                    let partial_failures = value["partial_failures"]
                        .as_array()
                        .expect("partial failures array");
                    assert_eq!(partial_failures.len(), 1);
                    assert_eq!(partial_failures[0]["project_id"].as_i64(), Some(1_001));
                    assert_eq!(
                        partial_failures[0]["reason_code"].as_str(),
                        Some("linked_project_missing")
                    );
                    assert_eq!(
                        partial_failures[0]["remediation_command"].as_str(),
                        Some("am doctor reconstruct")
                    );
                    assert_eq!(value["diagnostics"]["degraded"].as_bool(), Some(true));
                    assert!(
                        value["diagnostics"]["remediation_hints"]
                            .as_array()
                            .is_some_and(|hints| hints.iter().any(|hint| hint
                                .as_str()
                                .is_some_and(|text| text.contains("product thread summary")))),
                        "expected product thread summary remediation hint: {value}"
                    );
                });
            },
        );
    }

    #[test]
    fn fetch_inbox_product_skips_linked_projects_without_matching_agent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-inbox-missing-agent.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime installs product inbox context");
                    let pool = seed_pool();

                    let healthy_project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/product-inbox-healthy",
                    )
                    .await
                    {
                        Outcome::Ok(project) => project,
                        other => panic!("ensure healthy project failed: {other:?}"),
                    };
                    let missing_agent_project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/product-inbox-missing-agent",
                    )
                    .await
                    {
                        Outcome::Ok(project) => project,
                        other => panic!("ensure missing-agent project failed: {other:?}"),
                    };

                    let sender = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        "BlueLake",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register sender failed: {other:?}"),
                    };
                    let recipient = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        "RedPeak",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register recipient failed: {other:?}"),
                    };
                    match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        missing_agent_project.id.unwrap_or(0),
                        "GoldRiver",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("register unrelated project agent failed: {other:?}"),
                    }

                    let product = match mcp_agent_mail_db::queries::ensure_product(
                        &cx,
                        &pool,
                        None,
                        Some("prod-missing-agent"),
                    )
                    .await
                    {
                        Outcome::Ok(product) => product,
                        other => panic!("ensure product failed: {other:?}"),
                    };
                    match mcp_agent_mail_db::queries::link_product_to_projects(
                        &cx,
                        &pool,
                        product.id.unwrap_or(0),
                        &[
                            healthy_project.id.unwrap_or(0),
                            missing_agent_project.id.unwrap_or(0),
                        ],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("link product projects failed: {other:?}"),
                    }

                    match mcp_agent_mail_db::queries::create_message_with_recipients(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        sender.id.unwrap_or(0),
                        "Healthy project message",
                        "body from healthy linked project",
                        Some("PRODUCT-MISSING-AGENT"),
                        "normal",
                        false,
                        "[]",
                        &[(recipient.id.unwrap_or(0), "to")],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("create healthy message failed: {other:?}"),
                    }

                    let ctx = McpContext::new(cx.clone(), 1);
                    let response = fetch_inbox_product(
                        &ctx,
                        "prod-missing-agent".to_string(),
                        "RedPeak".to_string(),
                        Some(10),
                        Some(false),
                        Some(true),
                        None,
                    )
                    .await
                    .expect("fetch_inbox_product should ignore linked projects without RedPeak");
                    let value: serde_json::Value =
                        serde_json::from_str(&response).expect("parse inbox json");
                    let messages = value.as_array().expect("messages array");
                    assert_eq!(messages.len(), 1);
                    assert_eq!(messages[0]["subject"], "Healthy project message");
                    assert_eq!(messages[0]["from"], "BlueLake");
                    assert_eq!(
                        messages[0]["project_id"].as_i64(),
                        Some(healthy_project.id.unwrap_or(0))
                    );
                    assert!(
                        messages[0]["body_md"]
                            .as_str()
                            .is_some_and(|body| body.contains("healthy linked project")),
                        "expected healthy project body in product inbox: {value}"
                    );
                });
            },
        );
    }

    #[test]
    fn fetch_inbox_product_reports_orphaned_linked_project() {
        use mcp_agent_mail_db::sqlmodel::Value;

        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-inbox-orphaned-link.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::current().expect("runtime installs orphaned product inbox context");
                    let pool = seed_pool();

                    let healthy_project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/product-inbox-orphaned-healthy",
                    )
                    .await
                    {
                        Outcome::Ok(project) => project,
                        other => panic!("ensure healthy project failed: {other:?}"),
                    };
                    let sender = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        "BlueLake",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register sender failed: {other:?}"),
                    };
                    let recipient = match mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        "RedPeak",
                        "coder",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        Outcome::Ok(agent) => agent,
                        other => panic!("register recipient failed: {other:?}"),
                    };
                    let product = match mcp_agent_mail_db::queries::ensure_product(
                        &cx,
                        &pool,
                        None,
                        Some("prod-inbox-orphaned-link"),
                    )
                    .await
                    {
                        Outcome::Ok(product) => product,
                        other => panic!("ensure product failed: {other:?}"),
                    };
                    match mcp_agent_mail_db::queries::link_product_to_projects(
                        &cx,
                        &pool,
                        product.id.unwrap_or(0),
                        &[healthy_project.id.unwrap_or(0)],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("link healthy product project failed: {other:?}"),
                    }

                    let direct =
                        mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
                            .expect("open direct fixture db");
                    direct
                        .execute_raw("PRAGMA foreign_keys = OFF")
                        .expect("disable foreign keys for orphaned product link fixture");
                    // 8b32425d refuses a link to a project that does not exist,
                    // so make the orphan the way a legacy mailbox has one: link
                    // the project, then lose it.
                    direct
                        .execute_sync(
                            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (?, ?, ?, ?)",
                            &[
                                Value::BigInt(1_777),
                                Value::Text("removed-project-1777".to_string()),
                                Value::Text("/removed-project-1777".to_string()),
                                Value::BigInt(mcp_agent_mail_db::now_micros()),
                            ],
                        )
                        .expect("insert the project the orphaned link will name");
                    direct
                        .execute_sync(
                            "INSERT INTO product_project_links (product_id, project_id, created_at) VALUES (?, ?, ?)",
                            &[
                                Value::BigInt(product.id.unwrap_or(0)),
                                Value::BigInt(1_777),
                                Value::BigInt(mcp_agent_mail_db::now_micros()),
                            ],
                        )
                        .expect("insert orphaned product project link");
                    direct
                        .execute_sync("DELETE FROM projects WHERE id = ?", &[Value::BigInt(1_777)])
                        .expect("remove the linked project");
                    drop(direct);

                    match mcp_agent_mail_db::queries::create_message_with_recipients(
                        &cx,
                        &pool,
                        healthy_project.id.unwrap_or(0),
                        sender.id.unwrap_or(0),
                        "Healthy inbox message",
                        "body from healthy linked inbox project",
                        Some("PRODUCT-INBOX-ORPHANED"),
                        "normal",
                        false,
                        "[]",
                        &[(recipient.id.unwrap_or(0), "to")],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("create healthy message failed: {other:?}"),
                    }

                    let ctx = McpContext::new(cx.clone(), 1);
                    let response = fetch_inbox_product(
                        &ctx,
                        "prod-inbox-orphaned-link".to_string(),
                        "RedPeak".to_string(),
                        Some(10),
                        Some(false),
                        Some(true),
                        None,
                    )
                    .await
                    .expect("fetch_inbox_product should report orphaned linked project");
                    let value: serde_json::Value =
                        serde_json::from_str(&response).expect("parse product inbox json");

                    let messages = value["messages"].as_array().expect("messages array");
                    assert_eq!(messages.len(), 1);
                    assert_eq!(messages[0]["subject"], "Healthy inbox message");
                    assert_eq!(
                        messages[0]["project_id"].as_i64(),
                        healthy_project.id
                    );
                    assert!(
                        messages[0]["body_md"]
                            .as_str()
                            .is_some_and(|body| body.contains("healthy linked inbox project")),
                        "expected healthy project body in product inbox: {value}"
                    );

                    let partial_failures = value["partial_failures"]
                        .as_array()
                        .expect("partial failures array");
                    assert_eq!(partial_failures.len(), 1);
                    assert_eq!(partial_failures[0]["project_id"].as_i64(), Some(1_777));
                    assert_eq!(
                        partial_failures[0]["reason_code"].as_str(),
                        Some("linked_project_missing")
                    );
                    assert_eq!(
                        partial_failures[0]["remediation_command"].as_str(),
                        Some("am doctor reconstruct")
                    );
                    assert_eq!(value["diagnostics"]["degraded"].as_bool(), Some(true));
                    assert!(
                        value["diagnostics"]["remediation_hints"]
                            .as_array()
                            .is_some_and(|hints| hints.iter().any(|hint| hint
                                .as_str()
                                .is_some_and(|text| text.contains("product inbox")))),
                        "expected product inbox remediation hint: {value}"
                    );
                });
            },
        );
    }

    #[test]
    fn fetch_inbox_product_uses_archive_snapshot_when_live_db_is_stale() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("stale-product-inbox.sqlite3");
        let project_dir = storage_root
            .join("projects")
            .join("archive-product-project");
        let alice_dir = project_dir.join("agents").join("Alice");
        let bob_dir = project_dir.join("agents").join("Bob");
        let messages_dir = project_dir.join("messages").join("2026").join("04");
        std::fs::create_dir_all(&alice_dir).expect("create alice dir");
        std::fs::create_dir_all(&bob_dir).expect("create bob dir");
        std::fs::create_dir_all(&messages_dir).expect("create messages dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"archive-product-project","human_key":"/archive-product-project"}"#,
        )
        .expect("write project metadata");
        std::fs::write(
            alice_dir.join("profile.json"),
            r#"{"name":"Alice","program":"coder","model":"test","inception_ts":"2026-04-01T12:00:00Z","last_active_ts":"2026-04-01T12:00:00Z"}"#,
        )
        .expect("write alice profile");
        std::fs::write(
            bob_dir.join("profile.json"),
            r#"{"name":"Bob","program":"coder","model":"test","inception_ts":"2026-04-01T12:00:00Z","last_active_ts":"2026-04-01T12:00:00Z"}"#,
        )
        .expect("write bob profile");
        std::fs::write(
            messages_dir.join("2026-04-01T12-00-00Z__archive__9.md"),
            r#"---json
{
  "id": 9,
  "from": "Alice",
  "to": ["Bob"],
  "subject": "Archive inbox",
  "importance": "high",
  "created_ts": "2026-04-01T12:00:00Z"
}
---

archive body
"#,
        )
        .expect("write archive message");

        let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
            .expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'archive-product-project', '/archive-product-project', 1)",
            &[],
        )
        .expect("insert live project");
        conn.execute_sync(
            "INSERT INTO products (id, product_uid, name, created_at) VALUES (7, 'prod-stale', 'Product Stale', 2)",
            &[],
        )
        .expect("insert product");
        conn.execute_sync(
            "INSERT INTO product_project_links (product_id, project_id, created_at) VALUES (7, 1, 3)",
            &[],
        )
        .expect("insert product link");
        drop(conn);

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::for_testing();
                    let ctx = McpContext::new(cx.clone(), 1);
                    let response = fetch_inbox_product(
                        &ctx,
                        "prod-stale".to_string(),
                        "Bob".to_string(),
                        Some(10),
                        Some(false),
                        Some(true),
                        None,
                    )
                    .await
                    .expect("fetch_inbox_product should succeed");
                    let value: serde_json::Value =
                        serde_json::from_str(&response).expect("parse inbox json");
                    let messages = value.as_array().expect("messages array");
                    assert_eq!(messages.len(), 1);
                    assert_eq!(messages[0]["subject"], "Archive inbox");
                    assert_eq!(messages[0]["from"], "Alice");
                    assert!(
                        messages[0]["body_md"]
                            .as_str()
                            .is_some_and(|body| body.contains("archive body")),
                        "expected archive body in fetched message: {value}"
                    );

                    // Pagination must bind the acquired original mailbox, not
                    // the temporary filename of this reconstructed read pool.
                    let add_archive_message = |id: i64, created_ts: &str| {
                        let _publication =
                            crate::archive_read::WriteGuard::begin(&storage_root, Some(&db_path));
                        let metadata = serde_json::json!({
                            "id": id, "from": "Alice", "to": ["Bob"],
                            "subject": "Archive inbox", "importance": "high",
                            "created_ts": created_ts,
                        });
                        std::fs::write(
                            messages_dir.join(format!(
                                "{}__archive__{id}.md",
                                created_ts.replace(':', "-")
                            )),
                            format!("---json\n{metadata}\n---\n\narchive body\n"),
                        )
                        .expect("publish another archived message");
                    };
                    add_archive_message(10, "2026-04-01T12:00:01Z");
                    let first_pool = get_read_db_pool(&cx).await.expect("first archive pool");
                    assert!(first_pool.live_sqlite_path().is_none());
                    assert_eq!(
                        first_pool.source_sqlite_path(),
                        db_path.canonicalize().unwrap(),
                    );
                    let mut arguments = serde_json::json!({
                        "product_key": "prod-stale", "query": "archive",
                        "ranking": "recency", "limit": 1,
                    });
                    let first = call_product_search_tool(&ctx, arguments.clone())
                        .await
                        .expect("first archive search page");
                    assert_eq!(first["result"][0]["id"], 10);
                    assert!(first["next_cursor"].as_str().unwrap().starts_with("ps2:"));

                    add_archive_message(11, "2026-04-01T12:00:02Z");
                    let second_pool = get_read_db_pool(&cx).await.expect("rebuilt archive pool");
                    assert!(second_pool.live_sqlite_path().is_none());
                    assert_ne!(first_pool.sqlite_path(), second_pool.sqlite_path());
                    assert_eq!(
                        first_pool.source_sqlite_path(),
                        second_pool.source_sqlite_path()
                    );
                    arguments["cursor"] = first["next_cursor"].clone();
                    arguments["include_body_md"] = true.into();
                    let next = call_product_search_tool(&ctx, arguments)
                        .await
                        .expect("continue across private snapshot reconstruction");
                    assert_eq!(next["result"].as_array().unwrap().len(), 1);
                    assert_eq!(next["result"][0]["id"], 9);
                    assert!(
                        next["result"][0]["body_md"]
                            .as_str()
                            .unwrap()
                            .contains("archive body")
                    );
                });
            },
        );
    }

    #[test]
    fn fetch_inbox_product_surfaces_malformed_message_metadata() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-malformed-metadata.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx =
                        Cx::current().expect("runtime installs malformed product message context");
                    let pool = seed_pool();
                    let project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/product-malformed-project",
                    )
                    .await
                    {
                        asupersync::Outcome::Ok(project) => project,
                        other => panic!("ensure_project failed: {other:?}"),
                    };
                    let project_id = project.id.unwrap_or(0);
                    let sender = match mcp_agent_mail_db::queries::register_agent(
                        &cx, &pool, project_id, "BlueLake", "coder", "test", None, None, None,
                    )
                    .await
                    {
                        asupersync::Outcome::Ok(agent) => agent,
                        other => panic!("register sender failed: {other:?}"),
                    };
                    let recipient = match mcp_agent_mail_db::queries::register_agent(
                        &cx, &pool, project_id, "RedPeak", "coder", "test", None, None, None,
                    )
                    .await
                    {
                        asupersync::Outcome::Ok(agent) => agent,
                        other => panic!("register recipient failed: {other:?}"),
                    };
                    let product = match mcp_agent_mail_db::queries::ensure_product(
                        &cx,
                        &pool,
                        None,
                        Some("prod-malformed"),
                    )
                    .await
                    {
                        asupersync::Outcome::Ok(product) => product,
                        other => panic!("ensure_product failed: {other:?}"),
                    };
                    match mcp_agent_mail_db::queries::link_product_to_projects(
                        &cx,
                        &pool,
                        product.id.unwrap_or(0),
                        &[project_id],
                    )
                    .await
                    {
                        asupersync::Outcome::Ok(_) => {}
                        other => panic!("link_product_to_projects failed: {other:?}"),
                    }
                    let message = match mcp_agent_mail_db::queries::create_message_with_recipients(
                        &cx,
                        &pool,
                        project_id,
                        sender.id.unwrap_or(0),
                        "Malformed Product Metadata",
                        "body",
                        Some("prod-malformed-thread"),
                        "high",
                        true,
                        "[]",
                        &[(recipient.id.unwrap_or(0), "to")],
                    )
                    .await
                    {
                        asupersync::Outcome::Ok(message) => message,
                        other => panic!("create_message_with_recipients failed: {other:?}"),
                    };

                    let conn = match pool.acquire(&cx).await {
                        asupersync::Outcome::Ok(conn) => conn,
                        asupersync::Outcome::Err(err) => panic!("acquire failed: {err}"),
                        asupersync::Outcome::Cancelled(_) => panic!("acquire cancelled"),
                        asupersync::Outcome::Panicked(panic) => {
                            panic!("acquire panicked: {}", panic.message())
                        }
                    };
                    conn.execute_sync(
                        "UPDATE messages SET recipients_json = ?, attachments = ? WHERE id = ?",
                        &[
                            mcp_agent_mail_db::sqlmodel::Value::Text(
                                r#"{"to":"RedPeak"}"#.to_string(),
                            ),
                            mcp_agent_mail_db::sqlmodel::Value::Text("{not-json".to_string()),
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(message.id.unwrap_or(0)),
                        ],
                    )
                    .expect("poison message metadata");

                    let ctx = McpContext::new(cx.clone(), 1);
                    let response = fetch_inbox_product(
                        &ctx,
                        "prod-malformed".to_string(),
                        "RedPeak".to_string(),
                        Some(10),
                        Some(false),
                        Some(true),
                        None,
                    )
                    .await
                    .expect("fetch_inbox_product should succeed");
                    let value: serde_json::Value =
                        serde_json::from_str(&response).expect("parse inbox json");
                    let messages = value.as_array().expect("messages array");
                    assert_eq!(messages.len(), 1);
                    assert_eq!(
                        messages[0]["attachments"][0]["name"],
                        "[malformed-attachments-json]"
                    );
                });
            },
        );
    }

    #[test]
    fn products_link_refuses_orphaned_product_placeholder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_root = temp.path().join("storage");
        let db_path = temp.path().join("product-placeholder-link.sqlite3");

        with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &format!("sqlite:///{}", db_path.display())),
                ("STORAGE_ROOT", &storage_root.display().to_string()),
                ("WORKTREES_ENABLED", "1"),
            ],
            || {
                Config::reset_cached();
                let rt = RuntimeBuilder::current_thread()
                    .build()
                    .expect("build runtime");
                rt.block_on(async {
                    let cx = Cx::for_testing();
                    let pool = seed_pool();
                    let existing_project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/data/projects/products-orphaned-existing",
                    )
                    .await
                    {
                        Outcome::Ok(project) => project,
                        other => panic!("ensure existing project failed: {other:?}"),
                    };
                    let target_project = match mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/data/projects/products-orphaned-target",
                    )
                    .await
                    {
                        Outcome::Ok(project) => project,
                        other => panic!("ensure target project failed: {other:?}"),
                    };
                    let product = match mcp_agent_mail_db::queries::ensure_product(
                        &cx,
                        &pool,
                        None,
                        Some("prod-placeholder-link"),
                    )
                    .await
                    {
                        Outcome::Ok(product) => product,
                        other => panic!("ensure product failed: {other:?}"),
                    };
                    let product_id = product.id.expect("product id");
                    match mcp_agent_mail_db::queries::link_product_to_projects(
                        &cx,
                        &pool,
                        product_id,
                        &[existing_project.id.unwrap_or(0)],
                    )
                    .await
                    {
                        Outcome::Ok(_) => {}
                        other => panic!("seed product link failed: {other:?}"),
                    }

                    let conn = match pool.acquire(&cx).await {
                        Outcome::Ok(conn) => conn,
                        Outcome::Err(err) => panic!("acquire failed: {err}"),
                        Outcome::Cancelled(_) => panic!("acquire cancelled"),
                        Outcome::Panicked(panic) => {
                            panic!("acquire panicked: {}", panic.message())
                        }
                    };
                    conn.execute_sync(
                        "DELETE FROM products WHERE id = ?",
                        &[mcp_agent_mail_db::sqlmodel::Value::BigInt(product_id)],
                    )
                    .expect("delete products row");

                    // 8b32425d refuses a new link to a product whose row is gone:
                    // no recovery checkpoint could restore it. The refusal is
                    // permanent and typed, not a database error that reads as
                    // transient, and nothing is written.
                    let ctx = McpContext::new(cx.clone(), 1);
                    let refusal = products_link(
                        &ctx,
                        format!("[unknown-product-{product_id}]"),
                        target_project.human_key.clone(),
                    )
                    .await
                    .expect_err("linking a deleted product must be refused");
                    let data = refusal.data.as_ref().expect("refusal data");
                    assert_eq!(data["error"]["type"], "PRODUCT_DELETED", "{refusal:?}");
                    assert_eq!(data["error"]["recoverable"], false, "{refusal:?}");
                    let message = data["error"]["message"].as_str().unwrap_or_default();
                    assert!(
                        message.contains(&format!("Product {product_id} no longer exists")),
                        "{message}"
                    );
                    assert!(
                        !message.to_ascii_lowercase().contains("try again"),
                        "{message}"
                    );

                    let linked_projects = match mcp_agent_mail_db::queries::list_product_projects(
                        &cx, &pool, product_id,
                    )
                    .await
                    {
                        Outcome::Ok(projects) => projects,
                        other => panic!("list_product_projects failed: {other:?}"),
                    };
                    assert_eq!(
                        linked_projects
                            .iter()
                            .map(|project| project.id)
                            .collect::<Vec<_>>(),
                        vec![existing_project.id],
                        "the refused link must not be written; the seeded link stays"
                    );
                });
            },
        );
    }

    // -----------------------------------------------------------------------
    // generate_product_uid determinism (br-3h13.4.7)
    // -----------------------------------------------------------------------

    #[test]
    fn product_uid_from_different_pids_differs() {
        // UIDs include PID component, so sequential calls in same process differ via counter
        let a = generate_product_uid(1_000_000);
        let b = generate_product_uid(1_000_000);
        assert_ne!(
            a, b,
            "UIDs should differ even with same timestamp due to counter"
        );
    }

    #[test]
    fn product_uid_pads_to_32_chars() {
        // Even with a very small input, should pad to 32 chars
        let uid = generate_product_uid(1);
        assert_eq!(uid.len(), 32);
    }

    #[test]
    fn product_uid_large_timestamp() {
        let large_ts = 9_999_999_999_999_i64;
        let uid = generate_product_uid(large_ts);
        assert_eq!(uid.len(), 32);
        assert!(uid.chars().all(|c| c.is_ascii_hexdigit()));
    }

    // -----------------------------------------------------------------------
    // is_hex_uid boundary cases (br-3h13.4.7)
    // -----------------------------------------------------------------------

    #[test]
    fn hex_uid_exactly_8_chars() {
        assert!(is_hex_uid("abcdef12"));
        assert!(is_hex_uid("12345678"));
    }

    #[test]
    fn hex_uid_exactly_64_chars() {
        assert!(is_hex_uid(&"f".repeat(64)));
    }

    #[test]
    fn hex_uid_7_chars_rejected() {
        assert!(!is_hex_uid("abcdef1"));
    }

    #[test]
    fn hex_uid_65_chars_rejected() {
        assert!(!is_hex_uid(&"a".repeat(65)));
    }

    #[test]
    fn hex_uid_special_chars_rejected() {
        assert!(!is_hex_uid("abcdef1g")); // 'g' is not hex
        assert!(!is_hex_uid("abcdef12!")); // '!' is not hex
        assert!(!is_hex_uid("abc def12")); // space
    }

    #[test]
    fn hex_uid_whitespace_only_rejected() {
        assert!(!is_hex_uid("        ")); // 8 spaces after trim = empty
    }
}
