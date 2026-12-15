//! Search cluster tools
//!
//! Tools for message search and thread summarization:
//! - `search_messages`: Full-text search over messages
//! - `summarize_thread`: Extract thread summary

use fastmcp::McpErrorCode;
use fastmcp::prelude::*;
use mcp_agent_mail_core::{
    TailLatencyPhaseLedger, TailLatencyPhaseRecorder, append_tail_latency_evidence_if_configured,
};
use mcp_agent_mail_db::micros_to_iso;
use mcp_agent_mail_db::search_planner::MessageSearchCursorScope;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};

use crate::llm;
use crate::tool_util::{
    db_outcome_to_mcp_result, get_coalescer_bypass_read_db_pool, get_read_db_pool,
    legacy_tool_error, resolve_existing_project,
};

const MAX_SUMMARIZE_THREAD_IDS: usize = 128;
const MAX_MESSAGES_PER_SUMMARIZED_THREAD: usize = 1000;
const SEARCH_MESSAGES_DEFAULT_LIMIT: usize = 20;
const SEARCH_MESSAGES_RESULT_LIMIT_MAX: usize = 1000;
const SEARCH_MESSAGES_RESULT_LIMIT_MAX_I32: i32 = 1000;
const RECIPIENT_KIND_SEARCH_MAX_PAGES: usize = 16;
const RECIPIENT_KIND_SEARCH_PAGE_LIMIT: usize = 1000;

fn emit_tail_latency_evidence(ledger: &TailLatencyPhaseLedger) {
    if let Err(error) = append_tail_latency_evidence_if_configured(ledger) {
        tracing::debug!(
            operation = %ledger.operation,
            error = %error,
            "failed to append tail-latency phase ledger evidence"
        );
    }
}

fn parse_search_messages_window(
    limit: Option<i32>,
    offset: Option<i32>,
    cursor_present: bool,
) -> McpResult<(usize, usize, usize)> {
    let max_results = match limit {
        Some(value) if value > 0 => {
            usize::try_from(value.min(SEARCH_MESSAGES_RESULT_LIMIT_MAX_I32))
                .unwrap_or(SEARCH_MESSAGES_RESULT_LIMIT_MAX)
        }
        _ => SEARCH_MESSAGES_DEFAULT_LIMIT,
    };

    let offset_val = if cursor_present {
        0
    } else {
        match offset {
            Some(value) if value > 0 => usize::try_from(value).map_err(|_| {
                legacy_tool_error(
                    "INVALID_ARGUMENT",
                    format!("offset exceeds supported range: {value}"),
                    true,
                    json!({
                        "field": "offset",
                        "provided": value,
                    }),
                )
            })?,
            _ => 0,
        }
    };

    let planner_limit = max_results.saturating_add(offset_val);
    let max_window = mcp_agent_mail_db::search_planner::SEARCH_QUERY_LIMIT_MAX;
    if planner_limit > max_window {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "offset plus limit must be at most {max_window}, got offset {offset_val} plus limit {max_results}. Use cursor pagination via next_cursor for deeper result sets."
            ),
            true,
            json!({
                "field": "offset",
                "offset": offset_val,
                "limit": max_results,
                "max_window": max_window,
                "remediation": "use cursor pagination via next_cursor for deeper result sets",
            }),
        ));
    }

    Ok((max_results, offset_val, planner_limit))
}

fn invalid_message_search_cursor() -> McpError {
    legacy_tool_error(
        "INVALID_ARGUMENT",
        "invalid search cursor. Use next_cursor from the same project, query, filters, and read route, or start again without cursor.",
        true,
        json!({"field": "cursor"}),
    )
}

#[must_use]
pub(crate) const fn sender_filter_direction(
    sender_filter_present: bool,
) -> Option<mcp_agent_mail_db::search_planner::Direction> {
    if sender_filter_present {
        Some(mcp_agent_mail_db::search_planner::Direction::Outbox)
    } else {
        None
    }
}

pub(crate) fn normalize_sender_filter(sender_filter: String) -> String {
    mcp_agent_mail_core::models::normalize_agent_name(&sender_filter).unwrap_or(sender_filter)
}

/// Search result entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub id: i64,
    pub subject: String,
    pub importance: String,
    pub ack_required: i32,
    pub created_ts: Option<String>,
    pub thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    // No bcc: search has no viewer identity, so it cannot apply fetch_inbox's
    // "only the sender sees BCC" rule, and must not hand BCC lists to anyone
    // who can search the project (the Python search never returned them).
    /// Message body (Markdown). Populated only when the caller passes
    /// `include_body_md=true`; otherwise omitted from the JSON envelope so
    /// FTS5 result lists stay cheap by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_md: Option<String>,
    /// Concise reason codes explaining why this result ranked here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reason_codes: Vec<String>,
    /// Top score factors with contributions (present when explain=true).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub score_factors: Vec<mcp_agent_mail_db::search_planner::ScoreFactorSummary>,
    /// Relevance score of this hit (present when explain=true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

/// Search response wrapper
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub result: Vec<SearchResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistance: Option<mcp_agent_mail_db::QueryAssistance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<mcp_agent_mail_db::search_planner::ZeroResultGuidance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain: Option<mcp_agent_mail_db::search_planner::QueryExplain>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<SearchDiagnostics>,
}

/// Deterministic degraded-mode diagnostics extracted from explain metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchDiagnostics {
    pub degraded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_remaining_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_exhausted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_index_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_index_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remediation_hints: Vec<String>,
}

/// Mention count entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MentionCount {
    pub name: String,
    pub count: i64,
}

/// Aggregate top mention can be either a plain name string or a {name, count} object.
///
/// Legacy Python can emit either shape depending on whether LLM refinement overwrote the
/// heuristic `{name,count}` objects with a string[] list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TopMention {
    Name(String),
    Count(MentionCount),
}

/// Thread summary
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub participants: Vec<String>,
    pub key_points: Vec<String>,
    pub action_items: Vec<String>,
    pub total_messages: i64,
    pub open_actions: i64,
    pub done_actions: i64,
    pub mentions: Vec<MentionCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_references: Option<Vec<String>>,
}

/// Single thread summary response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleThreadResponse {
    pub thread_id: String,
    pub summary: ThreadSummary,
    pub examples: Vec<ExampleMessage>,
    /// True when the summary was refined with the conformance fixture's
    /// canned text instead of a model (test harness only; br-kp1in.21).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub llm_stub: bool,
}

/// Multi-thread aggregate response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiThreadResponse {
    pub threads: Vec<ThreadEntry>,
    pub aggregate: AggregateSummary,
    /// True when the digest was refined with the conformance fixture's
    /// canned text instead of a model (test harness only; br-kp1in.21).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub llm_stub: bool,
}

/// Thread entry in multi-thread response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadEntry {
    pub thread_id: String,
    pub summary: ThreadSummary,
}

/// Aggregate summary across threads
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregateSummary {
    pub top_mentions: Vec<TopMention>,
    pub key_points: Vec<String>,
    pub action_items: Vec<String>,
}

/// Example message for summaries
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExampleMessage {
    pub id: i64,
    pub from: String,
    pub subject: String,
    pub created_ts: String,
}

/// Check if a line starts with an ordered list prefix like "1. " or "2. ".
///
/// Only recognizes numbers 1-5 to match the Python implementation's
/// summarization logic and avoid false positives from version numbers.
fn is_ordered_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    // Must have at least one digit followed by a dot.
    if i == 0 || i >= bytes.len() || bytes[i] != b'.' {
        return false;
    }

    // Only recognize 1-5 as key points (parity with Python/tests).
    // This avoids false positives from things like "1.2.3" or larger lists.
    let num_str = &s[..i];
    if let Ok(val) = num_str.parse::<u32>() {
        if !(1..=5).contains(&val) {
            return false;
        }
    } else {
        return false;
    }

    // Must be followed by whitespace or end of string to be a list item.
    if let Some(&next) = bytes.get(i + 1)
        && !next.is_ascii_whitespace()
    {
        return false;
    }

    true
}

fn parse_thread_ids(thread_id: &str) -> Vec<String> {
    let mut parsed = Vec::new();
    let mut seen = HashSet::new();
    for candidate in thread_id
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let thread_id = candidate.to_string();
        if seen.insert(thread_id.clone()) {
            parsed.push(thread_id);
        }
    }
    parsed
}

fn parse_summarize_thread_limit(per_thread_limit: Option<i32>) -> McpResult<usize> {
    let msg_limit_raw = per_thread_limit.unwrap_or(50);
    if msg_limit_raw < 1 {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "Invalid argument value: per_thread_limit must be at least 1. Check that all parameters have valid values.",
            true,
            json!({"field":"per_thread_limit","error_detail":msg_limit_raw}),
        ));
    }
    let msg_limit = usize::try_from(msg_limit_raw).map_err(|_| {
        legacy_tool_error(
            "INVALID_ARGUMENT",
            "Invalid argument value: per_thread_limit exceeds supported range. Check that all parameters have valid values.",
            true,
            json!({"field":"per_thread_limit","error_detail":msg_limit_raw}),
        )
    })?;
    Ok(msg_limit.min(MAX_MESSAGES_PER_SUMMARIZED_THREAD))
}

fn explain_facet_value<'a>(
    explain: &'a mcp_agent_mail_db::search_planner::QueryExplain,
    key: &str,
) -> Option<&'a str> {
    explain.facets_applied.iter().find_map(|facet| {
        let (facet_key, facet_value) = facet.split_once(':')?;
        if facet_key.eq_ignore_ascii_case(key) {
            Some(facet_value)
        } else {
            None
        }
    })
}

fn parse_budget_tier_from_rerank_outcome(rerank_outcome: &str) -> Option<&str> {
    rerank_outcome
        .strip_prefix("skipped_by_budget_governor_")
        .filter(|tier| !tier.is_empty())
}

pub(crate) fn derive_search_diagnostics(
    explain: Option<&mcp_agent_mail_db::search_planner::QueryExplain>,
) -> Option<SearchDiagnostics> {
    let explain = explain?;
    let mut diagnostics = SearchDiagnostics::default();

    if let Some(outcome) = explain_facet_value(explain, "rerank_outcome") {
        if let Some(tier) = parse_budget_tier_from_rerank_outcome(outcome) {
            diagnostics.degraded = true;
            diagnostics
                .fallback_mode
                .get_or_insert_with(|| "hybrid_budget_governor".to_string());
            diagnostics.budget_tier = Some(tier.to_string());
            diagnostics.budget_exhausted = Some(tier.eq_ignore_ascii_case("critical"));
            diagnostics
                .remediation_hints
                .push("Reduce `limit` or narrow filters to avoid budget pressure.".to_string());
        } else if outcome.to_ascii_lowercase().contains("timeout") {
            diagnostics.degraded = true;
            diagnostics
                .fallback_mode
                .get_or_insert_with(|| "rerank_timeout".to_string());
            diagnostics.timeout_stage = Some("rerank".to_string());
            diagnostics
                .remediation_hints
                .push("Retry with tighter filters or switch to lexical mode.".to_string());
        } else if outcome.to_ascii_lowercase().contains("failed") {
            diagnostics.degraded = true;
            diagnostics
                .fallback_mode
                .get_or_insert_with(|| "rerank_failed".to_string());
            diagnostics
                .remediation_hints
                .push("Hybrid refinement failed; retry or use lexical mode.".to_string());
        }
    }

    if let Some(remaining_ms) = explain_facet_value(explain, "governor_remaining_budget_ms")
        .and_then(|value| value.parse::<u64>().ok())
    {
        diagnostics.budget_remaining_ms = Some(remaining_ms);
    }

    if let Some(tier) = explain_facet_value(explain, "governor_tier") {
        diagnostics.budget_tier = Some(tier.to_string());
        if diagnostics.budget_exhausted.is_none() {
            diagnostics.budget_exhausted = Some(tier.eq_ignore_ascii_case("critical"));
        }
    }

    if explain_facet_value(explain, "product_budget_limited")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        diagnostics.degraded = true;
        diagnostics
            .fallback_mode
            .get_or_insert_with(|| "product_sql_budget_governor".to_string());
        diagnostics.remediation_hints.push(
            "Continue with `next_cursor` or narrow product filters to stay within budget."
                .to_string(),
        );
    }

    if let Some(remaining_ms) = explain_facet_value(explain, "product_budget_remaining_ms")
        .and_then(|value| value.parse::<u64>().ok())
    {
        diagnostics.budget_remaining_ms = Some(remaining_ms);
    }

    if let Some(tier) = explain_facet_value(explain, "product_budget_tier") {
        diagnostics.budget_tier = Some(tier.to_string());
        diagnostics.budget_exhausted = Some(tier.eq_ignore_ascii_case("critical"));
    }

    if let Some(stage) = explain_facet_value(explain, "timeout_stage") {
        diagnostics.degraded = true;
        diagnostics.timeout_stage = Some(stage.to_string());
        diagnostics
            .remediation_hints
            .push("Search timed out in one stage; narrow query scope and retry.".to_string());
    }

    if diagnostics.degraded {
        Some(diagnostics)
    } else {
        None
    }
}

pub(crate) fn merge_search_index_diagnostics(
    diagnostics: Option<SearchDiagnostics>,
    health: &mcp_agent_mail_db::search_service::LexicalBackfillHealth,
) -> Option<SearchDiagnostics> {
    if !health.is_degraded() {
        return diagnostics;
    }

    let mut diagnostics = diagnostics.unwrap_or_default();
    diagnostics.degraded = true;
    diagnostics.search_index_state = Some(health.state.clone());
    diagnostics
        .search_index_reason
        .clone_from(&health.stale_reason);
    diagnostics
        .fallback_mode
        .get_or_insert_with(|| format!("search_index_{}", health.state));
    if let Some(remediation) = &health.safe_remediation
        && !diagnostics
            .remediation_hints
            .iter()
            .any(|hint| hint == remediation)
    {
        diagnostics.remediation_hints.push(remediation.clone());
    }
    Some(diagnostics)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn summarize_messages(
    rows: &[mcp_agent_mail_db::queries::ThreadMessageRow],
) -> ThreadSummary {
    const MENTION_TRIM: &[char] = &['.', ',', ':', ';', '(', ')', '[', ']', '{', '}'];

    let mut participants: HashSet<String> = HashSet::with_capacity(rows.len().min(16));
    let mut key_points: Vec<String> = Vec::with_capacity(8);
    let mut action_items: Vec<String> = Vec::with_capacity(8);
    let mut open_actions: i64 = 0;
    let mut done_actions: i64 = 0;
    let mut mentions: HashMap<String, i64> = HashMap::with_capacity(8);
    let mut code_references: HashSet<String> = HashSet::with_capacity(8);
    let mut seen_points: HashSet<String> = HashSet::with_capacity(16);
    let mut seen_actions: HashSet<String> = HashSet::with_capacity(16);

    for row in rows {
        participants.insert(row.from.clone());

        for line in row.body_md.lines() {
            let stripped = line.trim();
            if stripped.is_empty() {
                continue;
            }

            // Mentions
            for token in stripped.split_whitespace() {
                let cleaned_start = token.trim_start_matches(|c: char| {
                    MENTION_TRIM.contains(&c) || c == '"' || c == '\''
                });
                if let Some(rest) = cleaned_start.strip_prefix('@') {
                    let name = rest
                        .trim_matches(|c: char| MENTION_TRIM.contains(&c) || c == '"' || c == '\'');
                    if !name.is_empty() {
                        *mentions.entry(name.to_string()).or_insert(0) += 1;
                    }
                }
            }

            // Code references in backticks
            for snippet in backtick_snippets(stripped) {
                let snippet = snippet.trim();
                if (snippet.contains('/')
                    || snippet.contains(".py")
                    || snippet.contains(".ts")
                    || snippet.contains(".md")
                    || snippet.contains(".rs"))
                    && (1..=120).contains(&snippet.len())
                {
                    code_references.insert(snippet.to_string());
                }
            }

            // Checkbox actions (checked before bullet key_points to avoid double-counting)
            if stripped.starts_with("- [ ]")
                || stripped.starts_with("* [ ]")
                || stripped.starts_with("+ [ ]")
            {
                if seen_actions.insert(stripped.to_string()) {
                    open_actions += 1;
                    action_items.push(stripped.to_string());
                }
                continue;
            }
            if stripped.starts_with("- [x]")
                || stripped.starts_with("- [X]")
                || stripped.starts_with("* [x]")
                || stripped.starts_with("* [X]")
                || stripped.starts_with("+ [x]")
                || stripped.starts_with("+ [X]")
            {
                if seen_actions.insert(stripped.to_string()) {
                    done_actions += 1;
                    action_items.push(stripped.to_string());
                }
                continue;
            }

            // Bullet points and ordered lists => key points
            if stripped.starts_with('-')
                || stripped.starts_with('*')
                || stripped.starts_with('+')
                || is_ordered_prefix(stripped)
            {
                let mut cleaned = stripped.trim_start_matches(&['-', '+', '*', ' '][..]);
                if is_ordered_prefix(cleaned) {
                    let dot_pos = cleaned.find('.').unwrap_or(0);
                    cleaned = cleaned[dot_pos + 1..].trim_start();
                }
                let cleaned_str = cleaned.to_string();
                if !cleaned_str.is_empty() && seen_points.insert(cleaned_str.clone()) {
                    key_points.push(cleaned_str);
                }
            }

            let has_keyword = llm::contains_action_keyword(stripped);
            let is_open_action =
                llm::contains_any_action_keyword(stripped, &["FIXME", "TODO", "ACTION"]);

            if has_keyword && seen_actions.insert(stripped.to_string()) {
                if is_open_action {
                    open_actions += 1;
                }
                action_items.push(stripped.to_string());
            }
        }
    }

    let mut mentions_sorted: Vec<(String, i64)> = mentions.into_iter().collect();
    mentions_sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mentions = mentions_sorted
        .into_iter()
        .take(10)
        .map(|(name, count)| MentionCount { name, count })
        .collect::<Vec<_>>();

    let mut participants: Vec<String> = participants.into_iter().collect();
    participants.sort();

    let code_refs = if code_references.is_empty() {
        None
    } else {
        let mut refs: Vec<String> = code_references.into_iter().collect();
        refs.sort();
        Some(refs.into_iter().take(10).collect())
    };

    ThreadSummary {
        participants,
        key_points: key_points.into_iter().take(10).collect(),
        action_items: action_items.into_iter().take(10).collect(),
        total_messages: i64::try_from(rows.len()).unwrap_or(i64::MAX),
        open_actions,
        done_actions,
        mentions,
        code_references: code_refs,
    }
}

fn backtick_snippets(line: &str) -> Vec<&str> {
    let mut snippets = Vec::new();
    let mut start = None;

    for (idx, ch) in line.char_indices() {
        if ch != '`' {
            continue;
        }

        match start.take() {
            Some(content_start) if content_start < idx => snippets.push(&line[content_start..idx]),
            Some(_) => {}
            None => start = Some(idx + ch.len_utf8()),
        }
    }

    snippets
}

/// Parse a search mode string, returning a helpful error for invalid values.
pub(crate) fn parse_search_mode(
    mode_str: &str,
) -> Result<mcp_agent_mail_db::search_planner::RankingMode, McpError> {
    match mode_str.to_ascii_lowercase().as_str() {
        "relevance" | "bm25" => Ok(mcp_agent_mail_db::search_planner::RankingMode::Relevance),
        "recency" | "recent" => Ok(mcp_agent_mail_db::search_planner::RankingMode::Recency),
        _ => Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Invalid ranking value: \"{mode_str}\". Valid values: \"relevance\", \"recency\"."
            ),
            true,
            json!({
                "field": "ranking",
                "provided": mode_str,
                "valid_values": ["relevance", "recency"]
            }),
        )),
    }
}

/// Parse importance filter values (comma-separated).
pub(crate) fn parse_importance_list(
    raw: &str,
) -> Result<Vec<mcp_agent_mail_db::search_planner::Importance>, McpError> {
    let mut result = Vec::new();
    for token in raw.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        match mcp_agent_mail_db::search_planner::Importance::parse(token) {
            Some(imp) => result.push(imp),
            None => {
                return Err(legacy_tool_error(
                    "INVALID_ARGUMENT",
                    format!(
                        "Invalid importance value: \"{token}\". Valid values: \"low\", \"normal\", \"high\", \"urgent\"."
                    ),
                    true,
                    json!({
                        "field": "importance",
                        "provided": token,
                        "valid_values": ["low", "normal", "high", "urgent"]
                    }),
                ));
            }
        }
    }
    Ok(result)
}

fn parse_recipient_kind(raw: Option<&str>) -> McpResult<Option<String>> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let kind = raw.to_ascii_lowercase();
    if matches!(kind.as_str(), "to" | "cc" | "bcc") {
        Ok(Some(kind))
    } else {
        Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "recipient_kind must be one of: to, cc, bcc",
            true,
            json!({"field": "recipient_kind", "provided": raw}),
        ))
    }
}

fn merge_search_page_diagnostics(
    combined: &mut Option<SearchDiagnostics>,
    next: Option<SearchDiagnostics>,
) {
    let Some(next) = next else {
        return;
    };
    let Some(combined) = combined else {
        *combined = Some(next);
        return;
    };
    combined.degraded |= next.degraded;
    combined.fallback_mode = combined.fallback_mode.take().or(next.fallback_mode);
    combined.timeout_stage = combined.timeout_stage.take().or(next.timeout_stage);
    if next.budget_exhausted == Some(true) || combined.budget_tier.is_none() {
        combined.budget_tier = next.budget_tier.or_else(|| combined.budget_tier.take());
    }
    combined.budget_exhausted = match (combined.budget_exhausted, next.budget_exhausted) {
        (Some(a), Some(b)) => Some(a || b),
        (a, b) => a.or(b),
    };
    combined.budget_remaining_ms = match (combined.budget_remaining_ms, next.budget_remaining_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    for hint in next.remediation_hints {
        if !combined.remediation_hints.contains(&hint) {
            combined.remediation_hints.push(hint);
        }
    }
}

fn merge_search_page_explain(
    combined: &mut Option<mcp_agent_mail_db::search_planner::QueryExplain>,
    next: Option<mcp_agent_mail_db::search_planner::QueryExplain>,
) {
    let Some(next) = next else {
        return;
    };
    let Some(combined) = combined else {
        *combined = Some(next);
        return;
    };
    combined.used_like_fallback |= next.used_like_fallback;
    combined.denied_count = combined.denied_count.saturating_add(next.denied_count);
    combined.redacted_count = combined.redacted_count.saturating_add(next.redacted_count);
    if combined.method != next.method {
        let method = format!("page_method:{}", next.method);
        if !combined.facets_applied.contains(&method) {
            combined.facets_applied.push(method);
        }
    }
    for facet in next.facets_applied {
        if !combined.facets_applied.contains(&facet) {
            combined.facets_applied.push(facet);
        }
    }
    combined.facet_count = combined.facets_applied.len();
}

/// Apply delivery-kind filtering against the live pool while retaining the
/// search backend's ranking, visibility and cursor semantics. Each database
/// read, search page and total page count is bounded. A budget-limited response
/// retains a continuation, even when no match has been found yet. Cancellation
/// uses the caller's context.
/// Never infer delivery kind from recipient names or expose BCC identities.
#[allow(clippy::too_many_lines)]
async fn search_with_recipient_kind(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    query: &mcp_agent_mail_db::search_planner::SearchQuery,
    options: &mcp_agent_mail_db::search_service::SearchOptions,
    recipient_kind: Option<&str>,
) -> McpResult<(
    mcp_agent_mail_db::search_service::ScopedSearchResponse,
    Option<SearchDiagnostics>,
)> {
    use mcp_agent_mail_db::search_service::{execute_search, search_result_cursor};

    ctx.checkpoint()?;
    let Some(kind) = recipient_kind else {
        let response =
            db_outcome_to_mcp_result(execute_search(ctx.cx(), pool, query, options).await)?;
        let diagnostics = derive_search_diagnostics(response.explain.as_ref());
        return Ok((response, diagnostics));
    };
    let project_id = query.project_id.ok_or_else(|| {
        McpError::internal_error("recipient-kind search requires an explicit project")
    })?;
    let wanted = query.effective_limit();
    let mut paged_query = query.clone();
    paged_query.limit = Some(
        wanted
            .saturating_mul(4)
            .min(RECIPIENT_KIND_SEARCH_PAGE_LIMIT),
    );
    // Execute once even when this kind is absent, so query validation and
    // backend failures are not hidden by the cheap absence shortcut.
    let mut response =
        db_outcome_to_mcp_result(execute_search(ctx.cx(), pool, &paged_query, options).await)?;
    let mut page = std::mem::take(&mut response.results);
    let mut page_ranking = response.ranking;
    let mut next_cursor = response.next_cursor.take();
    let mut diagnostics = derive_search_diagnostics(response.explain.as_ref());
    let mut results = Vec::with_capacity(wanted);
    let mut seen_ids = HashSet::with_capacity(wanted);
    let mut seen_cursors = HashSet::new();
    if let Some(cursor) = &query.cursor {
        seen_cursors.insert(cursor.clone());
    }
    let mut checked_presence = false;
    let mut pages = 1;
    let mut budget_limited = false;
    loop {
        ctx.checkpoint()?;
        let ids: Vec<i64> = page.iter().map(|hit| hit.result.id).collect();
        let matches = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::message_ids_with_recipient_kind(
                ctx.cx(),
                pool,
                project_id,
                kind,
                &ids,
            )
            .await,
        )?;
        if !checked_presence {
            checked_presence = true;
            if matches.is_empty()
                && !db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::project_has_recipient_kind(
                        ctx.cx(),
                        pool,
                        project_id,
                        kind,
                    )
                    .await,
                )?
            {
                next_cursor = None;
                break;
            }
        }
        let mut omitted_match = false;
        for hit in page {
            if !matches.contains(&hit.result.id) || seen_ids.contains(&hit.result.id) {
                continue;
            }
            if results.len() == wanted {
                omitted_match = true;
                break;
            }
            seen_ids.insert(hit.result.id);
            results.push(hit);
        }
        if omitted_match {
            next_cursor = results
                .last()
                .map(|hit| search_result_cursor(&hit.result, page_ranking));
        }
        if next_cursor
            .as_ref()
            .is_some_and(|cursor| seen_cursors.contains(cursor))
        {
            return Err(McpError::internal_error(
                "recipient-kind search received a repeated backend cursor; refusing incomplete results",
            ));
        }
        if results.len() == wanted {
            break;
        }
        if next_cursor.is_some() && pages == RECIPIENT_KIND_SEARCH_MAX_PAGES {
            budget_limited = true;
            break;
        }
        let Some(cursor) = next_cursor.take() else {
            break;
        };
        seen_cursors.insert(cursor.clone());
        ctx.checkpoint()?;
        paged_query.cursor = Some(cursor);
        let next =
            db_outcome_to_mcp_result(execute_search(ctx.cx(), pool, &paged_query, options).await)?;
        pages += 1;
        response.sql_row_count = response.sql_row_count.saturating_add(next.sql_row_count);
        merge_search_page_diagnostics(
            &mut diagnostics,
            derive_search_diagnostics(next.explain.as_ref()),
        );
        merge_search_page_explain(&mut response.explain, next.explain);
        if let Some(next_audit) = next.audit_summary {
            let audit = response.audit_summary.get_or_insert_with(Default::default);
            audit.total_before = audit.total_before.saturating_add(next_audit.total_before);
            audit.visible_count = audit.visible_count.saturating_add(next_audit.visible_count);
            audit.redacted_count = audit
                .redacted_count
                .saturating_add(next_audit.redacted_count);
            audit.denied_count = audit.denied_count.saturating_add(next_audit.denied_count);
            audit.entries.extend(next_audit.entries);
        }
        if response.assistance.is_none() {
            response.assistance = next.assistance;
        }
        page_ranking = next.ranking;
        page = next.results;
        next_cursor = next.next_cursor;
    }
    response.results = results;
    response.next_cursor = next_cursor;
    if !response.results.is_empty() {
        // An early page can be entirely denied by scope while later pages
        // contain visible matches. Do not retain its zero-result guidance.
        response.guidance = None;
    }
    if let Some(explain) = &mut response.explain {
        explain
            .facets_applied
            .push(format!("recipient_kind:{kind}"));
        explain
            .facets_applied
            .push(format!("recipient_kind_pages:{pages}"));
        if budget_limited {
            explain
                .facets_applied
                .push("recipient_kind_budget_limited:true".to_string());
        }
        explain.facet_count = explain.facets_applied.len();
    }
    if budget_limited {
        merge_search_page_diagnostics(&mut diagnostics, Some(SearchDiagnostics {
            degraded: true,
            fallback_mode: Some("recipient_kind_page_budget".to_string()),
            budget_tier: Some("recipient_kind".to_string()),
            budget_exhausted: Some(true),
            remediation_hints: vec![
                "Continue with `next_cursor` and the same query and recipient_kind; this page does not prove search exhaustion.".to_string(),
            ],
            ..Default::default()
        }));
        response.guidance = Some(mcp_agent_mail_db::search_planner::ZeroResultGuidance {
            summary: "Recipient-kind search reached its page work budget; more candidates remain."
                .to_string(),
            suggestions: vec![mcp_agent_mail_db::search_planner::RecoverySuggestion {
                kind: "continue_search".to_string(),
                label: "Continue with next_cursor".to_string(),
                detail: Some(
                    "Keep the same query and filters to continue after the examined candidates."
                        .to_string(),
                ),
            }],
        });
    } else if response.results.is_empty() && response.guidance.is_none() {
        response.guidance = Some(mcp_agent_mail_db::search_planner::ZeroResultGuidance {
            summary: format!("No results found after applying recipient-kind filter `{kind}`."),
            suggestions: vec![mcp_agent_mail_db::search_planner::RecoverySuggestion {
                kind: "drop_recipient_kind_filter".to_string(),
                label: "Remove recipient-kind filter".to_string(),
                detail: Some("Retry without `--kind` to include to/cc/bcc matches.".to_string()),
            }],
        });
    }
    ctx.checkpoint()?;
    Ok((response, diagnostics))
}

const MICROS_PER_DAY: i64 = 86_400_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeBoundary {
    StartInclusive,
    EndInclusive,
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value.and_then(|candidate| {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn alias_conflict_error(
    canonical_field: &str,
    first_name: &str,
    first_value: &str,
    second_name: &str,
    second_value: &str,
) -> McpError {
    legacy_tool_error(
        "INVALID_ARGUMENT",
        format!(
            "Conflicting {canonical_field} values: {first_name}=\"{first_value}\" and {second_name}=\"{second_value}\"."
        ),
        true,
        json!({
            "field": canonical_field,
            "first": { "name": first_name, "value": first_value },
            "second": { "name": second_name, "value": second_value }
        }),
    )
}

pub(crate) fn resolve_text_filter_alias(
    canonical_field: &'static str,
    canonical_value: Option<String>,
    alias_values: &[(&'static str, Option<String>)],
) -> Result<Option<String>, McpError> {
    let mut chosen: Option<(&'static str, String)> =
        non_empty_trimmed(canonical_value).map(|value| (canonical_field, value));

    for (alias_name, alias_value) in alias_values {
        let Some(alias_value) = non_empty_trimmed(alias_value.clone()) else {
            continue;
        };
        if let Some((chosen_name, chosen_value)) = &chosen {
            if !chosen_value.eq_ignore_ascii_case(&alias_value) {
                return Err(alias_conflict_error(
                    canonical_field,
                    chosen_name,
                    chosen_value,
                    alias_name,
                    &alias_value,
                ));
            }
            continue;
        }
        chosen = Some((*alias_name, alias_value));
    }

    Ok(chosen.map(|(_, value)| value))
}

fn resolve_time_bound_alias(
    canonical_field: &'static str,
    canonical_value: Option<String>,
    alias_values: &[(&'static str, Option<String>)],
    boundary: TimeBoundary,
) -> Result<Option<i64>, McpError> {
    let mut chosen: Option<(&'static str, String, i64)> = None;

    for (name, raw_value) in std::iter::once((canonical_field, canonical_value)).chain(
        alias_values
            .iter()
            .map(|(name, value)| (*name, value.clone())),
    ) {
        let Some(value) = non_empty_trimmed(raw_value) else {
            continue;
        };
        let micros = parse_iso_to_micros_with_boundary(&value, name, boundary)?;
        if let Some((chosen_name, chosen_value, chosen_micros)) = &chosen {
            if *chosen_micros != micros {
                return Err(alias_conflict_error(
                    canonical_field,
                    chosen_name,
                    chosen_value,
                    name,
                    &value,
                ));
            }
            continue;
        }
        chosen = Some((name, value, micros));
    }

    Ok(chosen.map(|(_, _, micros)| micros))
}

pub(crate) fn parse_time_range_with_aliases(
    date_start: Option<String>,
    date_end: Option<String>,
    start_aliases: &[(&'static str, Option<String>)],
    end_aliases: &[(&'static str, Option<String>)],
) -> Result<mcp_agent_mail_db::search_planner::TimeRange, McpError> {
    let min_ts = resolve_time_bound_alias(
        "date_start",
        date_start,
        start_aliases,
        TimeBoundary::StartInclusive,
    )?;
    let max_ts = resolve_time_bound_alias(
        "date_end",
        date_end,
        end_aliases,
        TimeBoundary::EndInclusive,
    )?;

    if let (Some(start), Some(end)) = (min_ts, max_ts)
        && start > end
    {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "Invalid date range: date_start must be less than or equal to date_end.",
            true,
            json!({
                "field": "date_range",
                "date_start_micros": start,
                "date_end_micros": end
            }),
        ));
    }

    Ok(mcp_agent_mail_db::search_planner::TimeRange { min_ts, max_ts })
}

/// Search over message subjects and bodies using the unified Search V3 service.
///
/// Query parser supports phrase, prefix, and boolean operators.
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `query`: Search query string
/// - `limit`: Max results (default: 20)
/// - `offset`: Pagination offset (default: 0; offset + effective limit <= 5000)
/// - `ranking`: Ranking mode: "relevance" (default) or "recency"
/// - `sender`: Filter by sender agent name (`from_agent` and `sender_name` are aliases)
/// - `importance`: Filter by importance: "low", "normal", "high", "urgent" (comma-separated)
/// - `thread_id`: Filter by thread ID
/// - `date_start`: Filter messages created at/after this ISO-8601 timestamp
/// - `date_end`: Filter messages created at/before this ISO-8601 timestamp
/// - `date_from`, `after`, `since`: Aliases of `date_start`
/// - `date_to`, `before`, `until`: Aliases of `date_end`
/// - `explain`: Include query plan explain metadata (default: false)
/// - `include_body_md`: Include the full `body_md` field on each result (default: false).
///   Default `false` preserves the lightweight FTS5 result-list cost; set `true` when the
///   caller intends to read the message contents directly from search output (e.g. when
///   `fetch_inbox` or `ReadMcpResourceTool` is unavailable from a spawned pane).
/// - `recipient_kind`: Keep direct or shared-mailbox deliveries as `to`, `cc`,
///   or `bcc`. Filtering never exposes BCC identities.
/// - `diagnostics`: Optional degraded-mode metadata for budget/timeout signals
///
/// # Returns
/// List of matching message summaries
///
/// # Conformance
/// Python-parity.
#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    clippy::too_many_lines
)]
#[tool(
    description = r#"Search over subject and body for a project using the unified Search V3 service.

Tips
----
- Query parser supports phrases ("build plan"), prefix (mig*), and boolean operators (plan AND users)
- Results default to relevance ranking; set `ranking="recency"` for newest-first
- Limit defaults to 20; raise for broad queries
- All filter parameters are optional; omit to search without filtering

Query examples
--------------
- Phrase search: `"build plan"`
- Prefix: `migrat*`
- Boolean: `plan AND users`
- Require urgent: `urgent AND deployment`

Parameters
----------
project_key : str
    Project identifier.
query : str
    Search query string.
limit : int
    Max results to return (default 20, max 1000).
offset : int
    Offset after filtering (default 0; offset plus limit at most 5000).
cursor : str
    Continue with next_cursor and the same project, query, and filters. Overrides offset.
ranking : str
    Ranking mode: "relevance" (default) or "recency" (newest first).
sender : str
    Filter by sender agent name (exact match). Aliases: `from_agent`, `sender_name`.
recipient_kind : str
    Keep direct agent or shared project-mailbox deliveries as "to", "cc", or "bcc".
    BCC identities are never returned.
    Sparse matches may reach the bounded page budget before filling limit. Continue with next_cursor,
    including when result is empty; diagnostics and guidance identify a partial page.
importance : str
    Filter by importance level(s). Comma-separated: "low", "normal", "high", "urgent".
thread_id : str
    Filter by thread ID (exact match).
date_start : str
    Inclusive lower bound for created timestamp.
date_end : str
    Inclusive upper bound for created timestamp.
    Aliases for start: `date_from`, `after`, `since`.
    Aliases for end: `date_to`, `before`, `until`.
    Date-only values are normalized in UTC (`date_end` includes the full day).
explain : bool
    If true, include query explain metadata in the response (default false).
include_body_md : bool
    Include full message bodies (default false).

Returns
-------
dict
    { result: [{ id, subject, importance, ack_required, created_ts, thread_id, from }], assistance?, guidance?, explain?, next_cursor?, diagnostics? }

`diagnostics` is present when degraded-mode signals are detected (budget governor pressure, stage timeout, recipient-kind page budget).

Examples
--------
Basic search:
```json
{"project_key":"/abs/path/backend","query":"build plan","limit":50}
```

Filtered search:
```json
{"project_key":"/abs/path/backend","query":"migration","sender":"BlueLake","recipient_kind":"cc","importance":"high,urgent","ranking":"recency"}
```"#
)]
pub async fn search_messages(
    ctx: &McpContext,
    project_key: String,
    query: String,
    limit: Option<i32>,
    offset: Option<i32>,
    cursor: Option<String>,
    ranking: Option<String>,
    sender: Option<String>,
    from_agent: Option<String>,
    sender_name: Option<String>,
    importance: Option<String>,
    thread_id: Option<String>,
    date_start: Option<String>,
    date_end: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    after: Option<String>,
    before: Option<String>,
    since: Option<String>,
    until: Option<String>,
    explain: Option<bool>,
    include_body_md: Option<bool>,
    recipient_kind: Option<String>,
) -> McpResult<String> {
    let mut phase = TailLatencyPhaseRecorder::new("search_messages");
    phase.mark("queue_wait");
    let include_body_md = include_body_md.unwrap_or(false);
    phase.set_include_bodies(include_body_md);
    let (max_results, offset_val, planner_limit) =
        parse_search_messages_window(limit, offset, cursor.is_some())?;
    // Legacy parity: empty query returns an empty result set (no DB call).
    let trimmed = query.trim();
    if let Some(token) = cursor.as_deref()
        && (trimmed.is_empty() || !MessageSearchCursorScope::accepts_syntax(token))
    {
        return Err(invalid_message_search_cursor());
    }
    let recipient_kind = parse_recipient_kind(recipient_kind.as_deref())?;

    if trimmed.is_empty() {
        phase.set_rows_returned(0);
        phase.mark("empty_query_short_circuit");
        let response = SearchResponse {
            result: Vec::new(),
            assistance: None,
            guidance: None,
            explain: None,
            next_cursor: None,
            diagnostics: None,
        };
        let response = serde_json::to_string(&response)
            .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))?;
        phase.mark("json_serialization");
        emit_tail_latency_evidence(&phase.finish("ok"));
        return Ok(response);
    }

    // Parse optional ranking mode
    let ranking_mode = match &ranking {
        Some(r) => parse_search_mode(r)?,
        None => mcp_agent_mail_db::search_planner::RankingMode::default(),
    };

    // Parse optional importance filter
    let importance_filter = match &importance {
        Some(imp) => parse_importance_list(imp)?,
        None => Vec::new(),
    };

    let sender_filter = resolve_text_filter_alias(
        "sender",
        sender,
        &[("from_agent", from_agent), ("sender_name", sender_name)],
    )?
    .map(normalize_sender_filter);
    let sender_direction = sender_filter_direction(sender_filter.is_some());

    // Parse optional date range timestamps (ISO-8601 → microseconds)
    let time_range = parse_time_range_with_aliases(
        date_start,
        date_end,
        &[("date_from", date_from), ("after", after), ("since", since)],
        &[("date_to", date_to), ("before", before), ("until", until)],
    )?;

    let pool = get_coalescer_bypass_read_db_pool()?;
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);
    phase.mark("scope_resolution");
    // Build a SearchQuery with all facets before validating its continuation.
    let mut search_query = mcp_agent_mail_db::search_planner::SearchQuery {
        text: trimmed.to_string(),
        doc_kind: mcp_agent_mail_db::search_planner::DocKind::Message,
        project_id: Some(project_id),
        product_id: None,
        importance: importance_filter,
        direction: sender_direction,
        agent_name: sender_filter,
        thread_id,
        ack_required: None,
        time_range,
        ranking: ranking_mode,
        limit: Some(planner_limit),
        cursor: None,
        // Always collect explain internally so degraded diagnostics remain deterministic
        // even when `explain=false` for the caller.
        explain: true,
        ..Default::default()
    };
    let cursor_scope = MessageSearchCursorScope::live(
        project_id,
        std::path::Path::new(pool.sqlite_path()),
        &search_query,
        recipient_kind.as_deref(),
    );
    search_query.cursor = cursor
        .as_deref()
        .map(|token| {
            cursor_scope
                .position(token)
                .map(str::to_owned)
                .ok_or_else(invalid_message_search_cursor)
        })
        .transpose()?;
    phase.mark("planner_query_build");

    let search_options = mcp_agent_mail_db::search_service::SearchOptions {
        track_telemetry: true,
        surface: Some("search_messages"),
        ..Default::default()
    };

    let (planner_response, diagnostics) = search_with_recipient_kind(
        ctx,
        &pool,
        &search_query,
        &search_options,
        recipient_kind.as_deref(),
    )
    .await?;
    phase.mark("search_service_query");
    if recipient_kind.is_some()
        && offset_val > planner_response.results.len()
        && planner_response.next_cursor.is_some()
    {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            "recipient-kind search reached its work budget before the requested offset; use cursor pagination without offset or narrow the query",
            true,
            json!({"field": "offset", "offset": offset_val}),
        ));
    }

    // Map planner SearchResult → tool SearchResult (legacy format)
    // Apply offset manually (planner doesn't support offset for simple search)
    let results: Vec<SearchResult> = planner_response
        .results
        .into_iter()
        .skip(offset_val)
        .take(max_results)
        .map(|scoped| {
            let r = scoped.result;
            SearchResult {
                id: r.id,
                subject: r.title,
                importance: r.importance.unwrap_or_default(),
                ack_required: i32::from(r.ack_required.unwrap_or(false)),
                created_ts: r.created_ts.map(micros_to_iso),
                thread_id: r.thread_id,
                topic: r.topic,
                from: r.from_agent.unwrap_or_default(),
                to: r.to.unwrap_or_default(),
                cc: r.cc.unwrap_or_default(),
                body_md: if include_body_md { Some(r.body) } else { None },
                reason_codes: r.reason_codes,
                score_factors: r.score_factors,
                score: if explain.unwrap_or(false) {
                    r.score
                } else {
                    None
                },
            }
        })
        .collect();
    phase.set_rows_returned(results.len());
    phase.mark(if include_body_md {
        "body_hydration_and_row_materialization"
    } else {
        "row_materialization"
    });

    tracing::debug!(
        "Searched messages in project {} for '{}' (limit: {}, offset: {}, ranking: {:?}, found: {})",
        project_key,
        trimmed,
        max_results,
        offset_val,
        ranking_mode,
        results.len()
    );

    let diagnostics = merge_search_index_diagnostics(
        diagnostics,
        &mcp_agent_mail_db::search_service::lexical_backfill_health(&pool),
    );
    phase.mark("diagnostics_derivation");
    let response = SearchResponse {
        result: results,
        assistance: planner_response.assistance,
        guidance: planner_response.guidance,
        explain: if explain.unwrap_or(false) {
            planner_response.explain
        } else {
            None
        },
        next_cursor: planner_response
            .next_cursor
            .as_deref()
            .map(|position| cursor_scope.bind(position)),
        diagnostics,
    };
    let response = serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))?;
    phase.mark("json_serialization");
    emit_tail_latency_evidence(&phase.finish("ok"));
    Ok(response)
}

/// Parse ISO-8601 date strings into a `TimeRange` (microsecond timestamps).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_time_range(
    date_start: Option<&str>,
    date_end: Option<&str>,
) -> Result<mcp_agent_mail_db::search_planner::TimeRange, McpError> {
    parse_time_range_with_aliases(
        date_start.map(ToString::to_string),
        date_end.map(ToString::to_string),
        &[],
        &[],
    )
}

/// Parse an ISO-8601 timestamp string to microseconds since epoch.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_iso_to_micros(s: &str, field: &str) -> Result<i64, McpError> {
    parse_iso_to_micros_with_boundary(s, field, TimeBoundary::StartInclusive)
}

fn parse_iso_to_micros_with_boundary(
    s: &str,
    field: &str,
    boundary: TimeBoundary,
) -> Result<i64, McpError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!("Invalid {field} timestamp: empty value."),
            true,
            json!({
                "field": field,
                "provided": s
            }),
        ));
    }

    if let Ok(ts) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Ok(ts.timestamp_micros());
    }

    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M"))
    {
        return Ok(naive.and_utc().timestamp_micros());
    }

    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let start_micros = date
            .and_hms_micro_opt(0, 0, 0, 0)
            .map(|naive| naive.and_utc().timestamp_micros())
            .ok_or_else(|| {
                legacy_tool_error(
                    "INVALID_ARGUMENT",
                    format!("Invalid {field} timestamp: \"{s}\"."),
                    true,
                    json!({
                        "field": field,
                        "provided": s
                    }),
                )
            })?;

        return match boundary {
            TimeBoundary::StartInclusive => Ok(start_micros),
            TimeBoundary::EndInclusive => {
                start_micros.checked_add(MICROS_PER_DAY - 1).ok_or_else(|| {
                    legacy_tool_error(
                        "INVALID_ARGUMENT",
                        format!("Invalid {field} timestamp: \"{s}\"."),
                        true,
                        json!({
                            "field": field,
                            "provided": s
                        }),
                    )
                })
            }
        };
    }

    Err(legacy_tool_error(
        "INVALID_ARGUMENT",
        format!(
            "Invalid {field} timestamp: \"{s}\". Use ISO-8601 format (e.g. \"2025-01-15T00:00:00Z\")."
        ),
        true,
        json!({
            "field": field,
            "provided": s,
            "expected_format": "ISO-8601 (e.g. 2025-01-15T00:00:00Z or 2025-01-15)"
        }),
    ))
}

/// Extract participants, key points, and action items for threads.
///
/// Single-thread mode (single `thread_id)`:
/// - Returns detailed summary with optional example messages
///
/// Multi-thread mode (comma-separated IDs like "TKT-1,TKT-2"):
/// - Returns aggregate digest across all threads
///
/// # Parameters
/// - `project_key`: Project identifier
/// - `thread_id`: Single ID or comma-separated IDs
/// - `include_examples`: Include up to 3 sample messages (single-thread mode only)
/// - `llm_mode`: Refine summary with AI (if enabled)
/// - `llm_model`: Override model for AI refinement
/// - `per_thread_limit`: Max messages per thread (default 50, max 1000)
///
/// # Conformance
/// Python-parity.
#[allow(clippy::too_many_lines)]
#[tool(
    description = "Extract participants, key points, and action items for one or more threads.\n\nSingle-thread mode (thread_id is a single ID):\n- Returns detailed summary with optional example messages\n- Response: { thread_id, summary: {participants[], key_points[], action_items[]}, examples[] }\n\nMulti-thread mode (thread_id is comma-separated IDs like \"TKT-1,TKT-2,TKT-3\"):\n- Returns aggregate digest across all threads\n- Response: { threads: [{thread_id, summary}], aggregate: {top_mentions[], key_points[], action_items[]} }\n\nParameters\n----------\nproject_key : str\n    Project identifier.\nthread_id : str\n    Single thread ID for detailed summary, OR comma-separated IDs for aggregate digest.\ninclude_examples : bool\n    If true (single-thread mode only), include up to 3 sample messages.\nllm_mode : bool\n    If true and LLM is enabled, refine the summary with AI.\nllm_model : Optional[str]\n    Override model name for the LLM call.\nper_thread_limit : int\n    Max messages to consider per thread (multi-thread mode).\n\nExamples\n--------\nSingle thread:\n```json\n{\"thread_id\": \"TKT-123\", \"include_examples\": true}\n```\n\nMultiple threads:\n```json\n{\"thread_id\": \"TKT-1,TKT-2,TKT-3\"}\n```"
)]
pub async fn summarize_thread(
    ctx: &McpContext,
    project_key: String,
    thread_id: String,
    include_examples: Option<bool>,
    llm_mode: Option<bool>,
    llm_model: Option<String>,
    per_thread_limit: Option<i32>,
) -> McpResult<String> {
    let with_examples = include_examples.unwrap_or(false);
    let use_llm = llm_mode.unwrap_or(true);
    let msg_limit = parse_summarize_thread_limit(per_thread_limit)?;

    let pool = get_read_db_pool(ctx.cx()).await?;
    // Summarizing reads; an unknown project is NOT_FOUND, never created.
    let project = resolve_existing_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    // Check if multi-thread mode (comma-separated)
    let thread_ids = parse_thread_ids(&thread_id);

    // Legacy parity: empty thread_id returns an empty multi-thread digest.
    if thread_ids.is_empty() {
        let response = MultiThreadResponse {
            threads: Vec::new(),
            aggregate: AggregateSummary {
                top_mentions: Vec::new(),
                key_points: Vec::new(),
                action_items: Vec::new(),
            },
            llm_stub: false,
        };
        return serde_json::to_string(&response)
            .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")));
    }

    if thread_ids.len() > MAX_SUMMARIZE_THREAD_IDS {
        return Err(legacy_tool_error(
            "INVALID_ARGUMENT",
            format!(
                "Too many thread IDs: {} provided, limit is {}. Reduce the comma-separated thread list.",
                thread_ids.len(),
                MAX_SUMMARIZE_THREAD_IDS
            ),
            true,
            json!({
                "field": "thread_id",
                "provided_count": thread_ids.len(),
                "limit": MAX_SUMMARIZE_THREAD_IDS,
            }),
        ));
    }

    if thread_ids.len() > 1 {
        // Multi-thread mode - aggregate across threads
        let mut all_mentions: HashMap<String, i64> = HashMap::with_capacity(16);
        let mut all_actions: Vec<String> = Vec::with_capacity(thread_ids.len() * 4);
        let mut all_points: Vec<String> = Vec::with_capacity(thread_ids.len() * 4);
        let mut threads: Vec<ThreadEntry> = Vec::with_capacity(thread_ids.len());

        for tid in &thread_ids {
            let messages = db_outcome_to_mcp_result(
                mcp_agent_mail_db::queries::list_thread_messages(
                    ctx.cx(),
                    &pool,
                    project_id,
                    tid,
                    Some(msg_limit),
                )
                .await,
            )?;

            let summary = summarize_messages(&messages);
            for mention in &summary.mentions {
                *all_mentions.entry(mention.name.clone()).or_insert(0) += mention.count;
            }
            all_actions.extend(summary.action_items.clone());
            all_points.extend(summary.key_points.clone());

            threads.push(ThreadEntry {
                thread_id: tid.clone(),
                summary,
            });
        }

        let mut mentions_sorted: Vec<(String, i64)> = all_mentions.into_iter().collect();
        mentions_sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let top_mentions = mentions_sorted
            .into_iter()
            .take(10)
            .map(|(name, count)| TopMention::Count(MentionCount { name, count }))
            .collect();

        let mut aggregate = AggregateSummary {
            top_mentions,
            key_points: all_points.into_iter().take(25).collect(),
            action_items: all_actions.into_iter().take(25).collect(),
        };

        // LLM refinement for multi-thread (if enabled)
        let config = &mcp_agent_mail_core::Config::get();
        let mut llm_stub = false;
        if use_llm && config.llm_enabled {
            let thread_context: Vec<(String, Vec<String>, Vec<String>)> = threads
                .iter()
                .take(llm::MAX_THREADS_FOR_CONTEXT)
                .map(|t| {
                    (
                        t.thread_id.clone(),
                        t.summary
                            .key_points
                            .iter()
                            .take(llm::MAX_KEY_POINTS_PER_THREAD)
                            .cloned()
                            .collect(),
                        t.summary
                            .action_items
                            .iter()
                            .take(llm::MAX_ACTIONS_PER_THREAD)
                            .cloned()
                            .collect(),
                    )
                })
                .collect();

            let system = llm::multi_thread_system_prompt();
            let user = llm::multi_thread_user_prompt(&thread_context);

            match llm::complete_system_user(ctx.cx(), config, system, &user, llm_model.as_deref())
                .await
            {
                Ok(output) => {
                    if let Some(parsed) = llm::parse_json_safely(&output.content) {
                        llm::apply_multi_thread_thread_revisions(&mut threads, &parsed);
                        aggregate = llm::merge_multi_thread_aggregate(&aggregate, &parsed);
                        llm_stub = output.is_conformance_fixture();
                    } else {
                        tracing::debug!(
                            "summarize_thread.llm_skipped: could not parse LLM response"
                        );
                    }
                }
                Err(e) => {
                    tracing::debug!("summarize_thread.llm_skipped: {e}");
                }
            }
        }

        let response = MultiThreadResponse {
            threads,
            aggregate,
            llm_stub,
        };

        tracing::debug!(
            "Summarized {} threads in project {} (llm: {}, limit: {})",
            thread_ids.len(),
            project_key,
            use_llm,
            msg_limit
        );

        serde_json::to_string(&response)
            .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
    } else {
        // Single-thread mode: per_thread_limit is documented for multi-thread
        // mode, so its default (50) must not cut a single thread to its newest
        // messages and under-report total_messages; an explicit value applies.
        let tid = &thread_ids[0];
        let messages = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::list_thread_messages(
                ctx.cx(),
                &pool,
                project_id,
                tid,
                per_thread_limit.map(|_| msg_limit),
            )
            .await,
        )?;

        let mut summary = summarize_messages(&messages);

        // LLM refinement (if enabled)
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

            match llm::complete_system_user(ctx.cx(), config, system, &user, llm_model.as_deref())
                .await
            {
                Ok(output) => {
                    if let Some(parsed) = llm::parse_json_safely(&output.content) {
                        summary = llm::merge_single_thread_summary(&summary, &parsed);
                        llm_stub = output.is_conformance_fixture();
                    } else {
                        tracing::debug!("thread_summary.llm_skipped: could not parse LLM response");
                    }
                }
                Err(e) => {
                    tracing::debug!("thread_summary.llm_skipped: {e}");
                }
            }
        }

        let examples = if with_examples {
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

        let response = SingleThreadResponse {
            thread_id: tid.clone(),
            summary,
            examples,
            llm_stub,
        };

        tracing::debug!(
            "Summarized thread {} in project {} (examples: {}, llm: {}, model: {:?}, messages: {})",
            tid,
            project_key,
            with_examples,
            use_llm,
            llm_model,
            messages.len()
        );

        serde_json::to_string(&response)
            .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use asupersync::{Cx, Outcome, runtime::RuntimeBuilder};
    use mcp_agent_mail_db::queries::ThreadMessageRow;
    use mcp_agent_mail_db::search_planner::{RankingMode, SearchQuery};
    use mcp_agent_mail_db::search_service::{SearchOptions, execute_search};
    use std::sync::Mutex;

    static RECIPIENT_SEARCH_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn with_recipient_search_corpus<F, Fut>(test: F)
    where
        F: FnOnce(McpContext, mcp_agent_mail_db::DbPool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        crate::test_support::with_isolated_mailbox(
            &RECIPIENT_SEARCH_TEST_LOCK,
            "recipient search",
            &[
                ("AM_SEARCH_ENGINE", "lexical"),
                ("AM_SEARCH_ENGINE_FOR_SEARCH_MESSAGES", "lexical"),
            ],
            |_| {
                let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
                runtime.block_on(async {
                    let cx = Cx::current().expect("runtime context");
                    let pool: mcp_agent_mail_db::DbPool =
                        crate::tool_util::get_db_pool().expect("seed pool").clone();
                    let conn = match pool.acquire(&cx).await {
                        Outcome::Ok(conn) => conn,
                        Outcome::Err(error) => panic!("acquire corpus connection: {error}"),
                        Outcome::Cancelled(reason) => panic!("acquire corpus connection cancelled: {reason:?}"),
                        Outcome::Panicked(payload) => panic!("acquire corpus connection panicked: {}", payload.message()),
                    };
                    conn.execute_raw("BEGIN IMMEDIATE").expect("begin corpus");
                    conn.execute_raw(
                        "INSERT INTO projects (id,slug,human_key,created_at) VALUES
                            (1,'kind-search','/tmp/kind-search',1),
                            (2,'other-search','/tmp/other-search',1);
                         INSERT INTO agents (id,project_id,name,program,model,inception_ts,last_active_ts) VALUES
                            (1,1,'BlueLake','test','test',1,1),
                            (2,1,'RedFox','test','test',1,1),
                            (3,1,'GreenHill','test','test',1,1),
                            (4,1,'AmberStone','test','test',1,1),
                            (5,1,'HiddenOwl','test','test',1,1),
                            (6,2,'OtherLake','test','test',1,1),
                            (7,2,'OtherOwl','test','test',1,1);",
                    ).expect("project and agent corpus");
                    use mcp_agent_mail_db::sqlmodel_core::Value;
                    for id in 1_i64..=96 {
                        // Equal timestamps and identical text exercise both cursor
                        // tie-breakers. The deliberately inaccurate envelope must
                        // never determine the delivery kind.
                        conn.execute_sync(
                            "INSERT INTO messages (id,project_id,sender_id,subject,body_md,created_ts,recipients_json)
                             VALUES (?,1,1,'needle','needle body',?,'{\"to\":[\"RedFox\"],\"cc\":[],\"bcc\":[\"HiddenOwl\"]}')",
                            &[Value::BigInt(id), Value::BigInt((id / 6 + 1) * 1_000_000)],
                        ).expect("message corpus");
                        conn.execute_sync(
                            "INSERT INTO message_recipients (message_id,agent_id,kind) VALUES (?,2,'to')",
                            &[Value::BigInt(id)],
                        ).expect("direct delivery");
                        if id % 3 == 0 {
                            conn.execute_sync(
                                "INSERT INTO message_recipients (message_id,agent_id,kind) VALUES (?1,3,'cc'),(?2,4,'cc')",
                                &[Value::BigInt(id), Value::BigInt(id)],
                            ).expect("two CC deliveries must produce one search hit");
                        }
                    }
                    conn.execute_raw(
                        "INSERT INTO message_recipients (message_id,agent_id,kind) VALUES (1,5,'bcc');
                         INSERT INTO messages (id,project_id,sender_id,subject,body_md,created_ts)
                            VALUES (1000,2,6,'needle','needle body',1000000000);
                         INSERT INTO message_recipients (message_id,agent_id,kind) VALUES (1000,7,'bcc');
                         COMMIT;",
                    ).expect("sparse and foreign deliveries");
                    drop(conn);
                    test(McpContext::new(cx, 1), pool).await;
                });
            },
        );
    }

    fn recipient_search_options() -> SearchOptions {
        SearchOptions {
            search_engine: Some(mcp_agent_mail_core::config::SearchEngine::Lexical),
            track_telemetry: false,
            ..Default::default()
        }
    }

    #[test]
    fn recipient_kind_search_drains_real_lexical_and_hint_only_pages_exactly() {
        with_recipient_search_corpus(|ctx, pool| async move {
            let options = recipient_search_options();
            for (text, ranking) in [
                ("needle", RankingMode::Relevance),
                ("needle", RankingMode::Recency),
                ("from:BlueLake", RankingMode::Relevance),
            ] {
                let mut query = SearchQuery::messages(text, 1);
                query.ranking = ranking;
                query.limit = Some(200);
                query.explain = true;
                let baseline = db_outcome_to_mcp_result(
                    execute_search(ctx.cx(), &pool, &query, &options).await,
                )
                .expect("unfiltered real search");
                assert_eq!(baseline.results.len(), 96, "full project corpus for {text}");
                if text == "from:BlueLake" {
                    assert_eq!(baseline.ranking, RankingMode::Recency);
                } else if ranking == RankingMode::Relevance {
                    assert!(
                        baseline
                            .results
                            .iter()
                            .all(|hit| hit.result.score.is_some_and(|score| score != 0.0)),
                        "exercise scored lexical execution, not an unscored fallback"
                    );
                }
                let expected: Vec<_> = baseline
                    .results
                    .iter()
                    .filter(|hit| hit.result.id % 3 == 0)
                    .map(|hit| (hit.result.id, hit.result.score))
                    .collect();
                query.limit = Some(2);
                let mut actual = Vec::new();
                let mut cursors = HashSet::new();
                loop {
                    let (page, diagnostics) =
                        search_with_recipient_kind(&ctx, &pool, &query, &options, Some("cc"))
                            .await
                            .expect("filtered real search");
                    assert!(page.results.len() <= 2);
                    assert!(diagnostics.is_none_or(|d| d.budget_exhausted != Some(true)));
                    actual.extend(
                        page.results
                            .into_iter()
                            .map(|hit| (hit.result.id, hit.result.score)),
                    );
                    let Some(cursor) = page.next_cursor else {
                        break;
                    };
                    assert!(
                        cursors.insert(cursor.clone()),
                        "continuation must advance for {text}"
                    );
                    assert!(cursors.len() <= 32, "filtered search must terminate");
                    query.cursor = Some(cursor);
                }
                assert_eq!(
                    actual, expected,
                    "retain order, scores and every matching ID for {text}"
                );
            }
        });
    }

    #[test]
    fn recipient_kind_search_sparse_budget_retains_a_resumable_empty_page() {
        with_recipient_search_corpus(|ctx, pool| async move {
            let mut query = SearchQuery::messages("from:BlueLake", 1);
            query.limit = Some(1);
            query.explain = true;
            let options = recipient_search_options();
            let (first, diagnostics) =
                search_with_recipient_kind(&ctx, &pool, &query, &options, Some("bcc"))
                    .await
                    .expect("bounded sparse search");
            assert!(
                first.results.is_empty(),
                "oldest BCC is beyond the first 64 candidates"
            );
            let diagnostics = diagnostics.expect("partial response is explicit");
            assert!(diagnostics.degraded);
            assert_eq!(diagnostics.budget_exhausted, Some(true));
            assert_eq!(
                diagnostics.fallback_mode.as_deref(),
                Some("recipient_kind_page_budget")
            );
            assert!(
                first
                    .explain
                    .unwrap()
                    .facets_applied
                    .contains(&"recipient_kind_pages:16".to_string())
            );
            assert_eq!(
                first.guidance.unwrap().suggestions[0].kind,
                "continue_search"
            );
            query.cursor = Some(
                first
                    .next_cursor
                    .expect("empty partial page must not report exhaustion"),
            );
            let (second, diagnostics) =
                search_with_recipient_kind(&ctx, &pool, &query, &options, Some("bcc"))
                    .await
                    .expect("continue sparse search");
            assert_eq!(
                second
                    .results
                    .iter()
                    .map(|hit| hit.result.id)
                    .collect::<Vec<_>>(),
                [1]
            );
            assert!(diagnostics.is_none_or(|d| d.budget_exhausted != Some(true)));
            if let Some(cursor) = second.next_cursor {
                query.cursor = Some(cursor);
                let (last, _) =
                    search_with_recipient_kind(&ctx, &pool, &query, &options, Some("bcc"))
                        .await
                        .expect("final cursor");
                assert!(last.results.is_empty());
                assert!(last.next_cursor.is_none());
            }
        });
    }

    async fn seed_shared_recipient_search_deliveries(
        ctx: &McpContext,
        pool: &mcp_agent_mail_db::DbPool,
    ) {
        let conn = match pool.acquire(ctx.cx()).await {
            Outcome::Ok(conn) => conn,
            Outcome::Err(error) => panic!("acquire shared corpus connection: {error}"),
            Outcome::Cancelled(reason) => {
                panic!("acquire shared corpus connection cancelled: {reason:?}");
            }
            Outcome::Panicked(payload) => {
                panic!(
                    "acquire shared corpus connection panicked: {}",
                    payload.message()
                );
            }
        };
        conn.execute_raw(
            "BEGIN IMMEDIATE;
             INSERT INTO messages (id,project_id,sender_id,subject,body_md,created_ts) VALUES
                (1001,2,6,'needle','shared CC body',1001000000),
                (1002,2,6,'needle','shared TO body',1002000000);
             INSERT INTO project_mailbox_deliveries (message_id,project_id,kind,delivered_ts) VALUES
                (95,1,'cc',20000000),
                (96,1,'cc',20000000),
                (1001,2,'cc',1001000000),
                (1002,2,'to',1002000000);
             COMMIT;",
        )
        .expect("shared-only, mixed and duplicate delivery corpus");
    }

    #[test]
    fn recipient_kind_search_includes_shared_deliveries_without_duplicate_hits() {
        with_recipient_search_corpus(|ctx, pool| async move {
            seed_shared_recipient_search_deliveries(&ctx, &pool).await;
            // Span more than one IN-list batch and repeat mixed direct/shared
            // matches. Foreign shared deliveries must remain outside project 1.
            let mut ids: Vec<i64> = (1..=700).collect();
            ids.extend([95, 96, 1001, 1002]);
            let matching = db_outcome_to_mcp_result(
                mcp_agent_mail_db::queries::message_ids_with_recipient_kind(
                    ctx.cx(),
                    &pool,
                    1,
                    "cc",
                    &ids,
                )
                .await,
            )
            .expect("batched direct and shared delivery query");
            let mut expected: HashSet<i64> = (1..=96).filter(|id| id % 3 == 0).collect();
            expected.insert(95);
            assert_eq!(matching, expected);
            assert!(
                db_outcome_to_mcp_result(
                    mcp_agent_mail_db::queries::project_has_recipient_kind(
                        ctx.cx(),
                        &pool,
                        2,
                        "cc",
                    )
                    .await,
                )
                .expect("shared-only kind is present")
            );
            for (kind, expected_id) in [("cc", 1001), ("to", 1002), ("bcc", 1000)] {
                let response = call_recipient_search_tool(&ctx, "other-search", kind, None, None)
                    .await
                    .expect("registered search tool includes shared deliveries");
                let hits = response["result"].as_array().expect("search hits");
                assert_eq!(hits.len(), 1, "{kind}");
                assert_eq!(hits[0]["id"], expected_id, "{kind}");
                assert!(hits[0].get("bcc").is_none(), "no BCC identities");
            }
        });
    }

    #[test]
    fn shared_recipient_kind_search_preserves_sparse_continuation() {
        with_recipient_search_corpus(|ctx, pool| async move {
            seed_shared_recipient_search_deliveries(&ctx, &pool).await;
            let conn = match pool.acquire(ctx.cx()).await {
                Outcome::Ok(conn) => conn,
                Outcome::Err(error) => panic!("acquire sparse corpus connection: {error}"),
                Outcome::Cancelled(reason) => {
                    panic!("acquire sparse corpus connection cancelled: {reason:?}");
                }
                Outcome::Panicked(payload) => {
                    panic!(
                        "acquire sparse corpus connection panicked: {}",
                        payload.message()
                    );
                }
            };
            conn.execute_raw("BEGIN IMMEDIATE")
                .expect("begin sparse corpus");
            for id in 2000_i64..2080 {
                use mcp_agent_mail_db::sqlmodel_core::Value;
                conn.execute_sync(
                    "INSERT INTO messages (id,project_id,sender_id,subject,body_md,created_ts)
                     VALUES (?,2,6,'needle','newer direct message',2000000000)",
                    &[Value::BigInt(id)],
                )
                .expect("newer message");
                conn.execute_sync(
                    "INSERT INTO message_recipients (message_id,agent_id,kind) VALUES (?,7,'to')",
                    &[Value::BigInt(id)],
                )
                .expect("newer direct delivery");
            }
            conn.execute_raw("COMMIT").expect("commit sparse corpus");
            drop(conn);

            let mut query = SearchQuery::messages("from:OtherLake", 2);
            query.limit = Some(1);
            let options = recipient_search_options();
            let (first, diagnostics) =
                search_with_recipient_kind(&ctx, &pool, &query, &options, Some("cc"))
                    .await
                    .expect("bounded shared-kind search");
            assert!(
                first.results.is_empty(),
                "shared CC is beyond the first 64 candidates"
            );
            assert_eq!(
                diagnostics
                    .expect("partial page diagnostics")
                    .budget_exhausted,
                Some(true)
            );
            query.cursor = Some(
                first
                    .next_cursor
                    .expect("shared-only kind must not report exhaustion"),
            );
            let (second, _) = search_with_recipient_kind(&ctx, &pool, &query, &options, Some("cc"))
                .await
                .expect("continue to the shared delivery");
            assert_eq!(
                second
                    .results
                    .iter()
                    .map(|hit| hit.result.id)
                    .collect::<Vec<_>>(),
                [1001]
            );
        });
    }

    #[test]
    fn recipient_kind_search_rejects_partial_shared_schema() {
        with_recipient_search_corpus(|ctx, pool| async move {
            seed_shared_recipient_search_deliveries(&ctx, &pool).await;
            let conn = match pool.acquire(ctx.cx()).await {
                Outcome::Ok(conn) => conn,
                Outcome::Err(error) => panic!("acquire schema fixture connection: {error}"),
                Outcome::Cancelled(reason) => {
                    panic!("acquire schema fixture connection cancelled: {reason:?}");
                }
                Outcome::Panicked(payload) => {
                    panic!(
                        "acquire schema fixture connection panicked: {}",
                        payload.message()
                    );
                }
            };
            conn.execute_raw(
                "ALTER TABLE project_mailbox_deliveries RENAME TO retained_shared_deliveries",
            )
            .expect("retain shared data while making its expected table unavailable");
            drop(conn);

            let matching = mcp_agent_mail_db::queries::message_ids_with_recipient_kind(
                ctx.cx(),
                &pool,
                1,
                "cc",
                &[95, 96],
            )
            .await;
            assert!(
                matches!(matching, Outcome::Err(_)),
                "a partial shared schema must not silently return direct-only matches"
            );
            let presence =
                mcp_agent_mail_db::queries::project_has_recipient_kind(ctx.cx(), &pool, 2, "cc")
                    .await;
            assert!(
                matches!(presence, Outcome::Err(_)),
                "a partial shared schema cannot prove a shared-only kind absent"
            );
        });
    }

    #[test]
    fn recipient_kind_database_truth_is_project_scoped_batched_and_duplicate_free() {
        with_recipient_search_corpus(|ctx, pool| async move {
            // More than the SQLite IN-list batch size, with duplicate IDs and
            // an existing foreign-project delivery in the second batch.
            let mut ids: Vec<i64> = (1..=700).collect();
            ids.extend([3, 6, 1000]);
            let matching = db_outcome_to_mcp_result(
                mcp_agent_mail_db::queries::message_ids_with_recipient_kind(
                    ctx.cx(),
                    &pool,
                    1,
                    "cc",
                    &ids,
                )
                .await,
            )
            .expect("batched delivery query");
            assert_eq!(
                matching,
                (1..=96).filter(|id| id % 3 == 0).collect::<HashSet<_>>()
            );
            let bcc = db_outcome_to_mcp_result(
                mcp_agent_mail_db::queries::message_ids_with_recipient_kind(
                    ctx.cx(),
                    &pool,
                    1,
                    "bcc",
                    &ids,
                )
                .await,
            )
            .expect("BCC is a delivery filter without recipient identity");
            assert_eq!(bcc, HashSet::from([1]));
            let mut query = SearchQuery::messages("needle", 2);
            query.limit = Some(1);
            query.explain = true;
            let (page, _) = search_with_recipient_kind(
                &ctx,
                &pool,
                &query,
                &recipient_search_options(),
                Some("cc"),
            )
            .await
            .expect("kind absent in selected project");
            assert!(page.results.is_empty());
            assert!(page.next_cursor.is_none());
            assert!(
                page.explain
                    .unwrap()
                    .facets_applied
                    .contains(&"recipient_kind_pages:1".to_string())
            );
        });
    }

    async fn call_search_tool(
        ctx: &McpContext,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        let router = fastmcp_server::ServerBuilder::new("recipient-kind-search-test", "0")
            .tool(crate::SearchMessages)
            .build()
            .into_router();
        let response = router
            .handle_tools_call(
                ctx,
                fastmcp::CallToolParams {
                    name: "search_messages".to_string(),
                    arguments: Some(arguments.clone()),
                    meta: None,
                },
                fastmcp_core::SessionState::new(),
                None,
                None,
            )
            .await
            .expect("registered recipient-kind tool call");
        assert_eq!(response.content.len(), 1, "one serialized search result");
        let fastmcp::legacy_2024::LegacyContent::Text { text: payload, .. } = &response.content[0]
        else {
            panic!("search tool must return JSON text content");
        };
        assert!(
            !payload.contains("HiddenOwl"),
            "search must not disclose BCC identities"
        );
        if response.is_error {
            Err(crate::test_support::search_refusal(
                &crate::SearchMessages,
                ctx,
                arguments,
                payload,
            )
            .await)
        } else {
            Ok(serde_json::from_str(payload).expect("tool JSON"))
        }
    }

    async fn call_recipient_search_tool(
        ctx: &McpContext,
        project_key: &str,
        kind: &str,
        offset: Option<i32>,
        cursor: Option<String>,
    ) -> Result<serde_json::Value, serde_json::Value> {
        call_search_tool(
            ctx,
            json!({
                "project_key": project_key,
                "query": "needle",
                "limit": 2,
                "offset": offset,
                "cursor": cursor,
                "ranking": "recency",
                "explain": true,
                "include_body_md": true,
                "recipient_kind": kind,
            }),
        )
        .await
    }

    #[test]
    fn search_tool_cursor_binds_query_facets_and_allows_page_controls() {
        with_recipient_search_corpus(|ctx, _| async move {
            let arguments = json!({
                "project_key": "kind-search",
                "query": "needle",
                "limit": 2,
                "ranking": "recency",
                "sender": "BlueLake",
                "importance": "normal,high",
                "date_start": "1970-01-01T00:00:00Z",
                "date_end": "1970-01-02T00:00:00Z",
                "recipient_kind": "cc",
            });
            let first = call_search_tool(&ctx, arguments.clone())
                .await
                .expect("first filtered page");
            let cursor = first["next_cursor"].as_str().expect("nonterminal page");
            assert_eq!(first["result"][0]["id"], 96);
            // Recency orders by timestamp DESC, then ID ASC. Deliveries
            // 90 and 93 share a timestamp on opposite sides of the cursor.
            assert_eq!(first["result"][1]["id"], 90);

            for (field, value) in [
                ("query", "body"),
                ("query", "needle thread:other"),
                ("ranking", "relevance"),
                ("sender", "RedFox"),
                ("importance", "normal"),
                ("thread_id", "other"),
                ("date_start", "1970-01-01T00:00:01Z"),
                ("date_end", "1970-01-03T00:00:00Z"),
                ("recipient_kind", "to"),
            ] {
                let mut changed = arguments.clone();
                changed["cursor"] = cursor.into();
                changed[field] = value.into();
                let error = call_search_tool(&ctx, changed)
                    .await
                    .expect_err("a different search must restart pagination");
                assert_eq!(error["error"]["type"], "INVALID_ARGUMENT", "{field}");
                assert_eq!(error["error"]["data"]["field"], "cursor", "{field}");
            }

            let mut continued = arguments;
            continued["cursor"] = cursor.into();
            continued["limit"] = 3.into();
            continued["explain"] = true.into();
            continued["include_body_md"] = true.into();
            continued["importance"] = "HIGH,normal,high".into();
            continued["recipient_kind"] = " CC ".into();
            continued["sender"] = serde_json::Value::Null;
            continued["from_agent"] = "BlueLake".into();
            continued["date_start"] = serde_json::Value::Null;
            continued["after"] = "1970-01-01T01:00:00+01:00".into();
            continued["date_end"] = "1970-01-02T01:00:00+01:00".into();
            let second = call_search_tool(&ctx, continued)
                .await
                .expect("same normalized request with different presentation");
            let ids: Vec<_> = second["result"]
                .as_array()
                .unwrap()
                .iter()
                .map(|hit| hit["id"].as_i64().unwrap())
                .collect();
            assert_eq!(ids, [93, 84, 87], "resume inside the tied timestamp");
            assert_eq!(second["result"][0]["body_md"], "needle body");
            assert!(second["result"][0]["score"].is_number());
        });
    }

    #[test]
    fn recipient_kind_tool_applies_offset_after_filtering_and_keeps_bcc_private() {
        with_recipient_search_corpus(|ctx, pool| async move {
            let mut query = SearchQuery::messages("needle", 1);
            query.ranking = RankingMode::Recency;
            query.limit = Some(200);
            let baseline = db_outcome_to_mcp_result(
                execute_search(ctx.cx(), &pool, &query, &recipient_search_options()).await,
            )
            .expect("baseline");
            let expected: Vec<_> = baseline
                .results
                .iter()
                .filter(|hit| hit.result.id % 3 == 0)
                .map(|hit| hit.result.id)
                .collect();
            let first = call_recipient_search_tool(&ctx, "kind-search", " CC ", Some(3), None)
                .await
                .expect("first search page");
            let ids = |payload: &serde_json::Value| {
                payload["result"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|hit| hit["id"].as_i64().unwrap())
                    .collect::<Vec<_>>()
            };
            assert_eq!(ids(&first), expected[3..5]);
            let second = call_recipient_search_tool(
                &ctx,
                "kind-search",
                "cc",
                Some(3),
                Some(first["next_cursor"].as_str().unwrap().to_string()),
            )
            .await
            .expect("continued search page");
            assert_eq!(ids(&second), expected[5..7], "cursor overrides offset");
            let bcc = call_recipient_search_tool(&ctx, "kind-search", "bcc", None, None)
                .await
                .expect("BCC search page");
            assert_eq!(
                ids(&bcc),
                [1],
                "stale recipients_json must not create false BCC matches"
            );
            assert!(bcc["result"][0].get("bcc").is_none());
            assert_eq!(bcc["result"][0]["body_md"], "needle body");
        });
    }

    #[test]
    fn recipient_kind_tool_rejects_cursors_from_other_projects_and_bad_tokens() {
        with_recipient_search_corpus(|ctx, _| async move {
            let first = call_recipient_search_tool(&ctx, "kind-search", "cc", None, None)
                .await
                .expect("source project page");
            let cursor = first["next_cursor"].as_str().expect("source cursor");
            for (project, token) in [
                ("other-search", cursor.to_string()),
                ("kind-search", String::new()),
                ("kind-search", "not-a-cursor".to_string()),
                ("kind-search", "s0000000000000000:i42".to_string()),
                ("kind-search", format!("{cursor}{}", "0".repeat(128))),
            ] {
                let error = call_recipient_search_tool(&ctx, project, "cc", None, Some(token))
                    .await
                    .expect_err("invalid cursor must not start or resume a page");
                assert_eq!(error["error"]["type"], "INVALID_ARGUMENT");
                assert_eq!(error["error"]["data"]["field"], "cursor");
            }
        });
    }

    #[test]
    fn recipient_kind_search_cancellation_is_an_error() {
        with_recipient_search_corpus(|ctx, pool| async move {
            let _ = ctx.request_cancellation().cancel();
            let mut query = SearchQuery::messages("needle", 1);
            query.limit = Some(1);
            assert!(
                search_with_recipient_kind(
                    &ctx,
                    &pool,
                    &query,
                    &recipient_search_options(),
                    Some("bcc"),
                )
                .await
                .is_err(),
                "cancellation must not become a successful empty page"
            );
        });
    }

    #[test]
    fn recipient_kind_search_merges_later_page_degradation() {
        let mut combined = Some(SearchDiagnostics {
            budget_tier: Some("interactive".into()),
            budget_remaining_ms: Some(90),
            ..Default::default()
        });
        merge_search_page_diagnostics(
            &mut combined,
            Some(SearchDiagnostics {
                degraded: true,
                fallback_mode: Some("lexical".into()),
                timeout_stage: Some("rerank".into()),
                budget_tier: Some("pressure".into()),
                budget_remaining_ms: Some(0),
                budget_exhausted: Some(true),
                remediation_hints: vec!["retry".into()],
                ..Default::default()
            }),
        );
        let diagnostics = combined.unwrap();
        assert!(diagnostics.degraded);
        assert_eq!(diagnostics.fallback_mode.as_deref(), Some("lexical"));
        assert_eq!(diagnostics.timeout_stage.as_deref(), Some("rerank"));
        assert_eq!(diagnostics.budget_tier.as_deref(), Some("pressure"));
        assert_eq!(diagnostics.budget_remaining_ms, Some(0));
        assert_eq!(diagnostics.budget_exhausted, Some(true));
        assert_eq!(diagnostics.remediation_hints, ["retry"]);
    }

    #[test]
    fn parse_thread_ids_trims_and_drops_empty_values() {
        let parsed = parse_thread_ids("  br-1, , br-2 ,,br-3  ");
        assert_eq!(parsed, vec!["br-1", "br-2", "br-3"]);
    }

    #[test]
    fn parse_thread_ids_empty_input_returns_empty_vec() {
        let parsed = parse_thread_ids("  , ,   ");
        assert_eq!(parsed, [] as [String; 0]);
    }

    #[test]
    fn parse_thread_ids_deduplicates_preserving_order() {
        let parsed = parse_thread_ids("br-2, br-1, br-2, br-3, br-1");
        assert_eq!(parsed, vec!["br-2", "br-1", "br-3"]);
    }

    #[test]
    fn summarize_thread_limit_defaults_and_accepts_positive_values() {
        assert_eq!(
            parse_summarize_thread_limit(None).expect("default limit should pass"),
            50
        );
        assert_eq!(
            parse_summarize_thread_limit(Some(7)).expect("positive limit should pass"),
            7
        );
    }

    #[test]
    fn summarize_thread_limit_rejects_non_positive_values() {
        assert!(parse_summarize_thread_limit(Some(0)).is_err());
        assert!(parse_summarize_thread_limit(Some(-5)).is_err());
    }

    #[test]
    fn summarize_thread_limit_caps_large_values() {
        assert_eq!(
            parse_summarize_thread_limit(Some(5_000)).expect("large limit should cap"),
            MAX_MESSAGES_PER_SUMMARIZED_THREAD
        );
    }

    #[test]
    fn search_messages_window_caps_returned_rows_but_allows_offset_headroom() {
        let (limit, offset, planner_limit) =
            parse_search_messages_window(Some(5_000), Some(3_500), false)
                .expect("window within planner cap should pass");

        assert_eq!(limit, SEARCH_MESSAGES_RESULT_LIMIT_MAX);
        assert_eq!(offset, 3_500);
        assert_eq!(planner_limit, 4_500);
    }

    #[test]
    fn search_messages_window_rejects_silent_planner_truncation() {
        let err = parse_search_messages_window(Some(1_000), Some(4_001), false)
            .expect_err("offset plus limit beyond planner cap should fail");

        assert!(err.to_string().contains("offset plus limit"));
        assert!(err.to_string().contains("next_cursor"));
    }

    #[test]
    fn search_messages_window_ignores_offset_when_cursor_is_present() {
        let (limit, offset, planner_limit) =
            parse_search_messages_window(Some(1_000), Some(i32::MAX), true)
                .expect("cursor pagination should ignore legacy offset");

        assert_eq!(limit, SEARCH_MESSAGES_RESULT_LIMIT_MAX);
        assert_eq!(offset, 0);
        assert_eq!(planner_limit, SEARCH_MESSAGES_RESULT_LIMIT_MAX);
    }

    #[test]
    fn sender_filter_direction_maps_present_sender_to_outbox_filter() {
        assert_eq!(
            sender_filter_direction(true),
            Some(mcp_agent_mail_db::search_planner::Direction::Outbox)
        );
        assert_eq!(sender_filter_direction(false), None);
    }

    #[test]
    fn normalize_sender_filter_uses_canonical_agent_case_when_known() {
        assert_eq!(
            normalize_sender_filter("bluelake".to_string()),
            "BlueLake".to_string()
        );
        assert_eq!(
            normalize_sender_filter("BackendHarmonizer".to_string()),
            "BackendHarmonizer".to_string()
        );
    }

    fn make_msg(from: &str, body: &str) -> ThreadMessageRow {
        ThreadMessageRow {
            id: 1,
            project_id: 1,
            sender_id: 1,
            thread_id: None,
            topic: None,
            subject: "test".to_string(),
            body_md: body.to_string(),
            importance: "normal".to_string(),
            ack_required: 0,
            created_ts: 0,
            recipients: "[]".to_string(),
            attachments: "[]".to_string(),
            from: from.to_string(),
        }
    }

    // -----------------------------------------------------------------------
    // is_ordered_prefix
    // -----------------------------------------------------------------------

    #[test]
    fn ordered_prefix_valid() {
        assert!(is_ordered_prefix("1. First item"));
        assert!(is_ordered_prefix("2. Second item"));
        assert!(is_ordered_prefix("5. Last supported"));
    }

    #[test]
    fn ordered_prefix_too_high() {
        // Only 1-5 are recognized
        assert!(!is_ordered_prefix("6. Sixth item"));
        assert!(!is_ordered_prefix("9. Ninth item"));
    }

    #[test]
    fn ordered_prefix_no_dot() {
        assert!(!is_ordered_prefix("1 no dot"));
    }

    #[test]
    fn ordered_prefix_too_short() {
        assert!(!is_ordered_prefix("1"));
        assert!(!is_ordered_prefix(""));
    }

    #[test]
    fn ordered_prefix_letter_start() {
        assert!(!is_ordered_prefix("a. letter"));
    }

    #[test]
    fn ordered_prefix_version_number() {
        assert!(!is_ordered_prefix("1.2.3 version"));
        assert!(!is_ordered_prefix("1.0.0"));
    }

    #[test]
    fn search_response_omits_assistance_when_absent() {
        let resp = SearchResponse {
            result: Vec::new(),
            assistance: None,
            guidance: None,
            explain: None,
            next_cursor: None,
            diagnostics: None,
        };
        let json = serde_json::to_string(&resp).expect("serialize search response");
        assert!(!json.contains("assistance"));
        assert!(!json.contains("guidance"));
        assert!(!json.contains("explain"));
        assert!(!json.contains("next_cursor"));
        assert!(!json.contains("diagnostics"));
    }

    #[test]
    fn search_response_includes_assistance_when_present() {
        let resp = SearchResponse {
            result: Vec::new(),
            assistance: Some(mcp_agent_mail_db::QueryAssistance {
                query_text: "thread:br-123 migration".to_string(),
                applied_filter_hints: Vec::new(),
                did_you_mean: Vec::new(),
            }),
            guidance: None,
            explain: None,
            next_cursor: None,
            diagnostics: None,
        };
        let json = serde_json::to_string(&resp).expect("serialize assisted search response");
        assert!(json.contains("assistance"));
        assert!(json.contains("thread:br-123"));
    }

    #[test]
    fn derive_search_diagnostics_detects_rerank_timeout() {
        let explain = mcp_agent_mail_db::search_planner::QueryExplain {
            method: "hybrid_v3".to_string(),
            normalized_query: Some("broken query".to_string()),
            used_like_fallback: false,
            facet_count: 1,
            facets_applied: vec!["rerank_outcome:timeout".to_string()],
            sql: "SELECT ...".to_string(),
            scope_policy: "unrestricted".to_string(),
            denied_count: 0,
            redacted_count: 0,
        };
        let diagnostics = derive_search_diagnostics(Some(&explain)).expect("diagnostics");
        assert!(diagnostics.degraded);
        assert_eq!(diagnostics.fallback_mode.as_deref(), Some("rerank_timeout"));
    }

    #[test]
    fn derive_search_diagnostics_detects_budget_governor_signal() {
        let explain = mcp_agent_mail_db::search_planner::QueryExplain {
            method: "hybrid_v3".to_string(),
            normalized_query: Some("deploy".to_string()),
            used_like_fallback: false,
            facet_count: 3,
            facets_applied: vec![
                "engine:Hybrid".to_string(),
                "rerank_outcome:skipped_by_budget_governor_critical".to_string(),
                "governor_remaining_budget_ms:12".to_string(),
            ],
            sql: "-- v3 pipeline".to_string(),
            scope_policy: "unrestricted".to_string(),
            denied_count: 0,
            redacted_count: 0,
        };
        let diagnostics = derive_search_diagnostics(Some(&explain)).expect("diagnostics");
        assert!(diagnostics.degraded);
        assert_eq!(
            diagnostics.fallback_mode.as_deref(),
            Some("hybrid_budget_governor")
        );
        assert_eq!(diagnostics.budget_tier.as_deref(), Some("critical"));
        assert_eq!(diagnostics.budget_remaining_ms, Some(12));
        assert_eq!(diagnostics.budget_exhausted, Some(true));
    }

    #[test]
    fn derive_search_diagnostics_detects_product_budget_signal() {
        let explain = mcp_agent_mail_db::search_planner::QueryExplain {
            method: "like_fallback".to_string(),
            normalized_query: None,
            used_like_fallback: true,
            facet_count: 4,
            facets_applied: vec![
                "product_id".to_string(),
                "product_budget_limited:true".to_string(),
                "product_budget_tier:tight".to_string(),
                "product_budget_remaining_ms:180".to_string(),
            ],
            sql: "SELECT ...".to_string(),
            scope_policy: "unrestricted".to_string(),
            denied_count: 0,
            redacted_count: 0,
        };

        let diagnostics = derive_search_diagnostics(Some(&explain)).expect("diagnostics");

        assert!(diagnostics.degraded);
        assert_eq!(
            diagnostics.fallback_mode.as_deref(),
            Some("product_sql_budget_governor")
        );
        assert_eq!(diagnostics.budget_tier.as_deref(), Some("tight"));
        assert_eq!(diagnostics.budget_remaining_ms, Some(180));
        assert_eq!(diagnostics.budget_exhausted, Some(false));
    }

    #[test]
    fn merge_search_index_diagnostics_reports_partial_index_state() {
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

        let diagnostics =
            merge_search_index_diagnostics(None, &health).expect("partial index diagnostics");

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
        assert!(
            diagnostics
                .remediation_hints
                .iter()
                .any(|hint| hint.contains("am robot search <query>"))
        );
    }

    #[test]
    fn merge_search_index_diagnostics_preserves_existing_budget_signal() {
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
                "process-global lexical bridge is serving another database".to_string(),
            ),
            safe_remediation: Some(
                "Run `am robot search <query>` to refresh Search V3 lexical backfill".to_string(),
            ),
        };
        let existing = SearchDiagnostics {
            degraded: true,
            fallback_mode: Some("hybrid_budget_governor".to_string()),
            budget_tier: Some("critical".to_string()),
            remediation_hints: vec!["Reduce `limit` or narrow filters.".to_string()],
            ..Default::default()
        };

        let diagnostics =
            merge_search_index_diagnostics(Some(existing), &health).expect("merged diagnostics");

        assert_eq!(
            diagnostics.fallback_mode.as_deref(),
            Some("hybrid_budget_governor")
        );
        assert_eq!(diagnostics.budget_tier.as_deref(), Some("critical"));
        assert_eq!(diagnostics.search_index_state.as_deref(), Some("stale"));
        assert_eq!(diagnostics.remediation_hints.len(), 2);
    }

    #[test]
    fn parse_search_mode_valid_values() {
        assert!(parse_search_mode("relevance").is_ok());
        assert!(parse_search_mode("recency").is_ok());
        assert!(parse_search_mode("bm25").is_ok());
        assert!(parse_search_mode("recent").is_ok());
        assert!(parse_search_mode("RELEVANCE").is_ok());
    }

    #[test]
    fn parse_search_mode_invalid_value() {
        let err = parse_search_mode("invalid");
        assert!(err.is_err());
    }

    #[test]
    fn parse_importance_list_valid() {
        let result = parse_importance_list("high,urgent").unwrap();
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn parse_importance_list_single() {
        let result = parse_importance_list("low").unwrap();
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn parse_importance_list_empty() {
        let result = parse_importance_list("").unwrap();
        assert_eq!(
            result,
            [] as [mcp_agent_mail_db::search_planner::Importance; 0]
        );
    }

    #[test]
    fn parse_importance_list_invalid() {
        let err = parse_importance_list("critical");
        assert!(err.is_err());
    }

    #[test]
    fn parse_time_range_valid_rfc3339() {
        let range = parse_time_range(Some("2025-01-15T00:00:00Z"), None).unwrap();
        assert!(range.min_ts.is_some());
        assert!(range.max_ts.is_none());
    }

    #[test]
    fn parse_time_range_both_bounds() {
        let range =
            parse_time_range(Some("2025-01-01T00:00:00Z"), Some("2025-12-31T23:59:59Z")).unwrap();
        assert!(range.min_ts.is_some());
        assert!(range.max_ts.is_some());
        assert!(range.min_ts.unwrap() < range.max_ts.unwrap());
    }

    #[test]
    fn parse_time_range_none() {
        let range = parse_time_range(None, None).unwrap();
        assert!(range.is_empty());
    }

    #[test]
    fn parse_time_range_invalid_format() {
        let err = parse_time_range(Some("not-a-date"), None);
        assert!(err.is_err());
    }

    #[test]
    fn parse_time_range_date_only_end_is_full_day_inclusive() {
        let range = parse_time_range(None, Some("2025-01-15")).unwrap();
        let expected = chrono::DateTime::parse_from_rfc3339("2025-01-15T23:59:59.999999Z")
            .expect("valid timestamp")
            .timestamp_micros();
        assert_eq!(range.max_ts, Some(expected));
    }

    #[test]
    fn parse_time_range_aliases_are_supported() {
        let range = parse_time_range_with_aliases(
            None,
            None,
            &[("since", Some("2025-01-15".to_string()))],
            &[("until", Some("2025-01-16".to_string()))],
        )
        .unwrap();
        assert!(range.min_ts.is_some());
        assert!(range.max_ts.is_some());
        assert!(range.min_ts.unwrap() < range.max_ts.unwrap());
    }

    #[test]
    fn parse_time_range_alias_conflict_is_rejected() {
        let err = parse_time_range_with_aliases(
            Some("2025-01-15T00:00:00Z".to_string()),
            None,
            &[("since", Some("2025-01-16T00:00:00Z".to_string()))],
            &[],
        );
        assert!(err.is_err());
    }

    #[test]
    fn resolve_text_filter_alias_allows_equivalent_casing() {
        let sender = resolve_text_filter_alias(
            "sender",
            Some("BlueLake".to_string()),
            &[("from_agent", Some("bluelake".to_string()))],
        )
        .unwrap();
        assert_eq!(sender.as_deref(), Some("BlueLake"));
    }

    #[test]
    fn parse_iso_to_micros_rfc3339() {
        let micros = parse_iso_to_micros("2025-01-15T12:30:00Z", "test").unwrap();
        assert!(micros > 0);
    }

    #[test]
    fn parse_iso_to_micros_invalid() {
        let err = parse_iso_to_micros("garbage", "test");
        assert!(err.is_err());
    }

    // -----------------------------------------------------------------------
    // summarize_messages: participants
    // -----------------------------------------------------------------------

    #[test]
    fn summarize_collects_participants() {
        let rows = vec![
            make_msg("Alice", "Hello"),
            make_msg("Bob", "Hi"),
            make_msg("Alice", "Again"),
        ];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.participants, vec!["Alice", "Bob"]);
    }

    #[test]
    fn summarize_empty_messages() {
        let summary = summarize_messages(&[]);
        assert_eq!(summary.participants, [] as [String; 0]);
        assert_eq!(summary.total_messages, 0);
    }

    // -----------------------------------------------------------------------
    // summarize_messages: mentions
    // -----------------------------------------------------------------------

    #[test]
    fn summarize_extracts_mentions() {
        let rows = vec![
            make_msg("Alice", "cc @Bob please review"),
            make_msg("Charlie", "@Bob and @Dave check this"),
        ];
        let summary = summarize_messages(&rows);
        let bob = summary.mentions.iter().find(|m| m.name == "Bob");
        assert!(bob.is_some());
        assert_eq!(bob.unwrap().count, 2);
    }

    #[test]
    fn summarize_mention_trims_punctuation() {
        // trim_matches strips: . , : ; ( ) [ ] { }
        // Note: @mention must start a whitespace-delimited token
        let rows = vec![make_msg("Alice", "Hi @Bob, please @Charlie.")];
        let summary = summarize_messages(&rows);
        let names: Vec<_> = summary.mentions.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"Bob"));
        assert!(names.contains(&"Charlie"));
    }

    // -----------------------------------------------------------------------
    // summarize_messages: key points from bullet lists
    // -----------------------------------------------------------------------

    #[test]
    fn summarize_extracts_bullet_key_points() {
        let rows = vec![make_msg(
            "Alice",
            "- First point\n- Second point\n* Third point",
        )];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.key_points.len(), 3);
        assert_eq!(summary.key_points[0], "First point");
    }

    #[test]
    fn summarize_extracts_ordered_list_key_points() {
        let rows = vec![make_msg("Alice", "1. First\n2. Second")];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.key_points.len(), 2);
    }

    // -----------------------------------------------------------------------
    // summarize_messages: action items
    // -----------------------------------------------------------------------

    #[test]
    fn summarize_detects_open_checkbox() {
        let rows = vec![make_msg("Alice", "- [ ] Write tests\n- [ ] Review code")];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.open_actions, 2);
        assert_eq!(summary.done_actions, 0);
    }

    #[test]
    fn summarize_detects_done_checkbox() {
        let rows = vec![make_msg("Alice", "- [x] Write tests\n- [X] Review code")];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.open_actions, 0);
        assert_eq!(summary.done_actions, 2);
    }

    #[test]
    fn summarize_detects_keyword_action_items() {
        let rows = vec![make_msg(
            "Alice",
            "TODO: fix the bug\nFIXME: handle edge case",
        )];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.action_items.len(), 2);
    }

    #[test]
    fn summarize_keyword_case_insensitive() {
        let rows = vec![make_msg("Alice", "todo handle this\nblocked on review")];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.action_items.len(), 2);
    }

    #[test]
    fn summarize_keyword_substrings_do_not_count_as_actions() {
        let rows = vec![make_msg(
            "Alice",
            "The deploy is unblocked now\nNext.js route is green\nThis is actionable follow-up",
        )];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.action_items, [] as [String; 0]);
        assert_eq!(summary.open_actions, 0);
    }

    // -----------------------------------------------------------------------
    // summarize_messages: code references
    // -----------------------------------------------------------------------

    #[test]
    fn summarize_extracts_code_references() {
        let rows = vec![make_msg(
            "Alice",
            "Check `src/main.rs` and `docs/README.md`",
        )];
        let summary = summarize_messages(&rows);
        let refs = summary.code_references.unwrap_or_default();
        assert!(refs.contains(&"src/main.rs".to_string()));
        assert!(refs.contains(&"docs/README.md".to_string()));
    }

    #[test]
    fn summarize_no_code_refs_without_path_indicators() {
        let rows = vec![make_msg("Alice", "Check `simple_name` and `another`")];
        let summary = summarize_messages(&rows);
        assert!(summary.code_references.is_none());
    }

    #[test]
    fn summarize_code_ref_requires_backticks() {
        let rows = vec![make_msg("Alice", "Check src/main.rs without backticks")];
        let summary = summarize_messages(&rows);
        assert!(summary.code_references.is_none());
    }

    // -----------------------------------------------------------------------
    // summarize_messages: limits
    // -----------------------------------------------------------------------

    #[test]
    fn summarize_caps_key_points_at_10() {
        let body = (1..=15)
            .map(|i| format!("- Point {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let rows = vec![make_msg("Alice", &body)];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.key_points.len(), 10);
    }

    #[test]
    fn summarize_caps_mentions_at_10() {
        let body = (1..=15)
            .map(|i| format!("@user{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let rows = vec![make_msg("Alice", &body)];
        let summary = summarize_messages(&rows);
        assert!(summary.mentions.len() <= 10);
    }

    // -----------------------------------------------------------------------
    // SearchResponse serialization
    // -----------------------------------------------------------------------

    #[test]
    fn search_result_serializes_all_fields() {
        let result = SearchResult {
            id: 42,
            subject: "Test subject".to_string(),
            importance: "high".to_string(),
            ack_required: 1,
            created_ts: Some("2025-01-01T00:00:00Z".to_string()),
            thread_id: Some("thread-123".to_string()),
            topic: Some("br-abc.1".to_string()),
            from: "Alice".to_string(),
            to: vec![],
            cc: vec![],
            body_md: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            score: None,
        };
        let json = serde_json::to_string(&result).expect("serialize");
        assert!(json.contains("\"id\":42"));
        assert!(json.contains("\"subject\":\"Test subject\""));
        assert!(json.contains("\"importance\":\"high\""));
        assert!(json.contains("\"ack_required\":1"));
        assert!(json.contains("\"thread_id\":\"thread-123\""));
        assert!(json.contains("\"from\":\"Alice\""));
        // body_md is opt-in; absent by default to keep result lists cheap.
        assert!(!json.contains("body_md"));
    }

    #[test]
    fn search_result_null_optional_fields() {
        let result = SearchResult {
            id: 1,
            subject: "Test".to_string(),
            importance: "normal".to_string(),
            ack_required: 0,
            created_ts: None,
            thread_id: None,
            topic: None,
            from: "Bob".to_string(),
            to: vec![],
            cc: vec![],
            body_md: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            score: None,
        };
        let json = serde_json::to_string(&result).expect("serialize");
        assert!(json.contains("\"created_ts\":null"));
        // The explain-only score stays out of default responses.
        assert!(!json.contains("\"score\""));
        assert!(json.contains("\"thread_id\":null"));
        // Empty vecs should be omitted via skip_serializing_if
        assert!(!json.contains("reason_codes"));
        assert!(!json.contains("score_factors"));
        // body_md=None must be omitted from the envelope.
        assert!(!json.contains("body_md"));
    }

    #[test]
    fn search_result_explain_fields_present_when_populated() {
        use mcp_agent_mail_db::search_planner::ScoreFactorSummary;
        let result = SearchResult {
            id: 7,
            subject: "Explain test".to_string(),
            importance: "normal".to_string(),
            ack_required: 0,
            created_ts: None,
            thread_id: None,
            topic: None,
            from: "Alice".to_string(),
            to: vec![],
            cc: vec![],
            body_md: None,
            reason_codes: vec!["LexicalBm25".to_string(), "FusionWeightedBlend".to_string()],
            score_factors: vec![ScoreFactorSummary {
                key: "bm25".to_string(),
                contribution: 0.72,
                summary: "Strong BM25 match on query terms".to_string(),
            }],
            score: Some(0.72),
        };
        let json = serde_json::to_string(&result).expect("serialize");
        assert!(json.contains("\"reason_codes\":[\"LexicalBm25\""));
        assert!(json.contains("\"score\":0.72"));
        assert!(json.contains("\"score_factors\":[{"));
        assert!(json.contains("\"key\":\"bm25\""));
        assert!(json.contains("\"contribution\":0.72"));
    }

    #[test]
    fn search_result_includes_body_md_when_requested() {
        let result = SearchResult {
            id: 99,
            subject: "Body test".to_string(),
            importance: "normal".to_string(),
            ack_required: 0,
            created_ts: None,
            thread_id: None,
            topic: None,
            from: "Carol".to_string(),
            to: vec![],
            cc: vec![],
            body_md: Some("# Hello\n\nthis is the body".to_string()),
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            score: None,
        };
        let json = serde_json::to_string(&result).expect("serialize");
        assert!(json.contains("\"body_md\":\"# Hello"));
    }

    // -----------------------------------------------------------------------
    // TopMention enum serialization
    // -----------------------------------------------------------------------

    #[test]
    fn top_mention_name_variant_serializes_as_string() {
        let mention = TopMention::Name("Alice".to_string());
        let json = serde_json::to_string(&mention).expect("serialize");
        assert_eq!(json, "\"Alice\"");
    }

    #[test]
    fn top_mention_count_variant_serializes_as_object() {
        let mention = TopMention::Count(MentionCount {
            name: "Bob".to_string(),
            count: 5,
        });
        let json = serde_json::to_string(&mention).expect("serialize");
        assert!(json.contains("\"name\":\"Bob\""));
        assert!(json.contains("\"count\":5"));
    }

    #[test]
    fn top_mention_deserializes_from_string() {
        let mention: TopMention = serde_json::from_str("\"Charlie\"").expect("deserialize");
        assert!(matches!(mention, TopMention::Name(name) if name == "Charlie"));
    }

    #[test]
    fn top_mention_deserializes_from_object() {
        let json = r#"{"name":"Dave","count":3}"#;
        let mention: TopMention = serde_json::from_str(json).expect("deserialize");
        assert!(matches!(mention, TopMention::Count(mc) if mc.name == "Dave" && mc.count == 3));
    }

    // -----------------------------------------------------------------------
    // ThreadSummary serialization
    // -----------------------------------------------------------------------

    #[test]
    fn thread_summary_omits_code_refs_when_none() {
        let summary = ThreadSummary {
            participants: vec!["Alice".to_string()],
            key_points: Vec::new(),
            action_items: Vec::new(),
            total_messages: 1,
            open_actions: 0,
            done_actions: 0,
            mentions: Vec::new(),
            code_references: None,
        };
        let json = serde_json::to_string(&summary).expect("serialize");
        assert!(!json.contains("code_references"));
    }

    #[test]
    fn thread_summary_includes_code_refs_when_present() {
        let summary = ThreadSummary {
            participants: vec!["Alice".to_string()],
            key_points: Vec::new(),
            action_items: Vec::new(),
            total_messages: 1,
            open_actions: 0,
            done_actions: 0,
            mentions: Vec::new(),
            code_references: Some(vec!["src/main.rs".to_string()]),
        };
        let json = serde_json::to_string(&summary).expect("serialize");
        assert!(json.contains("\"code_references\""));
        assert!(json.contains("\"src/main.rs\""));
    }

    // -----------------------------------------------------------------------
    // summarize_messages: edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn summarize_handles_whitespace_only_body() {
        let rows = vec![make_msg("Alice", "   \n\t  \n  ")];
        let summary = summarize_messages(&rows);
        assert_eq!(summary.key_points, [] as [String; 0]);
        assert!(summary.mentions.is_empty());
    }

    #[test]
    fn summarize_handles_very_long_lines() {
        let long_line = "x".repeat(10000);
        let rows = vec![make_msg("Alice", &format!("- {long_line}"))];
        let summary = summarize_messages(&rows);
        // Should extract the point but may truncate
        assert_ne!(summary.key_points, [] as [String; 0]);
    }

    #[test]
    fn summarize_mention_at_start_of_line() {
        let rows = vec![make_msg("Alice", "@Bob please check this")];
        let summary = summarize_messages(&rows);
        assert!(summary.mentions.iter().any(|m| m.name == "Bob"));
    }

    #[test]
    fn summarize_mention_not_extracted_from_email() {
        // Email addresses should not be extracted as mentions
        let rows = vec![make_msg("Alice", "Contact alice@example.com")];
        let summary = summarize_messages(&rows);
        // "example.com" should not be in mentions
        assert!(!summary.mentions.iter().any(|m| m.name == "example.com"));
    }
}
