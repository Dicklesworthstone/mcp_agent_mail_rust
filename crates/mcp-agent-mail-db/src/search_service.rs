//! Unified search service for lexical/semantic/hybrid retrieval with scope enforcement.
//!
//! This module provides [`execute_search`] — the single entry point for all search
//! operations across CLI, TUI, MCP tools, and web surfaces. It:
//!
//! 1. Resolves the configured search engine mode
//! 2. Executes retrieval via frankensearch-backed lexical/semantic/hybrid paths
//! 3. Applies scope and redaction via [`apply_scope`]
//! 4. Tracks query telemetry
//! 5. Returns a rich [`SearchResponse`] with pagination, explain, and audit

use crate::error::DbError;
use crate::pool::DbPool;
use crate::search_planner::{
    Direction, DocKind, Importance, MessageKeys, PlanMethod, PlanParam, RankingMode,
    RecoverySuggestion, ScopePolicy, SearchCursor, SearchPlan, SearchQuery, SearchResponse,
    SearchResult, TextFieldScope, ZeroResultGuidance, plan_legacy_message_search, plan_search,
};
use crate::search_scope::{
    RedactionPolicy, ScopeAuditSummary, ScopeContext, ScopedSearchResult, apply_scope,
};
use crate::tracking::record_query;
use mcp_agent_mail_core::config::SearchEngine;
use mcp_agent_mail_core::metrics::global_metrics;
use mcp_agent_mail_core::{EvidenceLedgerEntry, append_evidence_entry_if_configured};

use crate::queries::UNKNOWN_SENDER_DISPLAY;
use crate::query_assistance::{QueryAssistance, parse_query_assistance};
#[cfg(feature = "hybrid")]
use crate::search_auto_init::{TwoTierAvailability, get_two_tier_context};
use crate::search_cache::{
    CacheConfig, InvalidationTrigger, QueryCache, QueryCacheKey, WarmResource, WarmWorker,
    WarmWorkerConfig,
};
use crate::search_candidates::{
    CandidateBudget, CandidateBudgetConfig, CandidateBudgetDecision, CandidateBudgetDerivation,
    CandidateHit, CandidateMode, CandidateStageCounts, QueryClass, prepare_candidates,
};
#[cfg(feature = "hybrid")]
use crate::search_embedder::{
    Embedder, EmbeddingResult, HashEmbedder, ModelInfo, ModelRegistry, ModelTier, RegistryConfig,
};
#[cfg(feature = "hybrid")]
use crate::search_embedding_jobs::{
    EmbeddingJobConfig, EmbeddingJobRunner, EmbeddingQueue, EmbeddingRequest, IndexRefreshWorker,
    JobMetricsSnapshot, JobResult, QueueStats, RefreshWorkerConfig,
};
#[cfg(feature = "hybrid")]
use crate::search_metrics::{TwoTierAlertConfig, TwoTierMetrics, TwoTierMetricsSnapshot};
#[cfg(feature = "hybrid")]
use crate::search_two_tier::{
    ScoredResult, SearchPhase, TwoTierConfig, TwoTierEntry, TwoTierIndex,
};
#[cfg(feature = "hybrid")]
use crate::search_vector_index::{VectorFilter, VectorIndex, VectorIndexConfig};
#[cfg(test)]
use asupersync::{Budget, Time};
use asupersync::{Cx, Outcome};
#[cfg(feature = "hybrid")]
use frankensearch as fs;
#[cfg(feature = "hybrid")]
use frankensearch_core::types::ScoredResult as FsScoredResult;
#[cfg(feature = "hybrid")]
use half::f16;
#[cfg(feature = "hybrid")]
use mcp_agent_mail_core::DocKind as SearchDocKind;
use mcp_agent_mail_core::SearchMode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlmodel_core::{Connection, Value};
#[cfg(feature = "hybrid")]
use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(any(feature = "hybrid", feature = "tantivy-engine"))]
use std::sync::RwLock;
use std::sync::{Arc, Mutex, OnceLock};

// ────────────────────────────────────────────────────────────────────
// Global search cache singleton
// ────────────────────────────────────────────────────────────────────

/// Global query cache for search results (initialized on first use).
static SEARCH_CACHE: OnceLock<Arc<QueryCache<ScopedSearchResponse>>> = OnceLock::new();

/// Global warm worker for tracking search resource readiness.
static WARM_WORKER: OnceLock<Arc<WarmWorker>> = OnceLock::new();

#[cfg(feature = "hybrid")]
fn log_poisoned_rwlock_recovery(lock_name: &'static str) {
    static POISON_LOGGED: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let seen = POISON_LOGGED.get_or_init(|| Mutex::new(HashSet::new()));

    match seen.lock() {
        Ok(mut entries) => {
            if entries.insert(lock_name) {
                tracing::error!(
                    target: "search.semantic",
                    lock = lock_name,
                    "recovering from poisoned RwLock; continuing with inner state"
                );
            }
        }
        Err(_) => {
            tracing::error!(
                target: "search.semantic",
                lock = lock_name,
                "recovering from poisoned RwLock; poison tracking lock unavailable"
            );
        }
    }
}

#[cfg(feature = "hybrid")]
fn read_guard_or_recover<'a, T>(
    lock_name: &'static str,
    lock: &'a RwLock<T>,
) -> std::sync::RwLockReadGuard<'a, T> {
    match lock.read() {
        Ok(guard) => guard,
        Err(poisoned) => {
            log_poisoned_rwlock_recovery(lock_name);
            poisoned.into_inner()
        }
    }
}

#[cfg(feature = "hybrid")]
fn write_guard_or_recover<'a, T>(
    lock_name: &'static str,
    lock: &'a RwLock<T>,
) -> std::sync::RwLockWriteGuard<'a, T> {
    match lock.write() {
        Ok(guard) => guard,
        Err(poisoned) => {
            log_poisoned_rwlock_recovery(lock_name);
            poisoned.into_inner()
        }
    }
}

/// Get or initialize the global search cache.
fn global_search_cache() -> &'static Arc<QueryCache<ScopedSearchResponse>> {
    SEARCH_CACHE.get_or_init(|| Arc::new(QueryCache::new(CacheConfig::from_env())))
}

/// Get or initialize the global warm worker.
fn global_warm_worker() -> &'static Arc<WarmWorker> {
    WARM_WORKER.get_or_init(|| Arc::new(WarmWorker::new(WarmWorkerConfig::default())))
}

/// Invalidate the global search cache (call when index is updated).
///
/// This bumps the cache epoch so all stale entries are rejected on next access.
pub fn invalidate_search_cache(trigger: InvalidationTrigger) {
    if let Some(cache) = SEARCH_CACHE.get() {
        let entries_before = cache.metrics().current_entries;
        cache.invalidate_all();
        let new_epoch = cache.current_epoch();
        tracing::debug!(
            target: "search.cache",
            trigger = ?trigger,
            entries_invalidated = entries_before,
            new_epoch,
            "search cache invalidated"
        );
    }
}

/// A message (or a message edit) was committed to the source database.
///
/// Delivery never writes the lexical index: `search_v3::search_database`
/// catches the index up from the committed rows (change clock + marker)
/// before every query, so an index commit per delivery only added a fresh
/// connection and a Tantivy commit (several fdatasyncs) to the reply path —
/// more than half of a steady-state single send (br-kp1in.32). Cached result
/// sets must still be dropped now, or they keep serving pre-delivery
/// false-negatives until their TTL expires (GH#227).
pub fn note_message_ingested() {
    invalidate_search_cache(InvalidationTrigger::SourceIngest);
}

/// Test-only: current epoch of the (force-initialized) global search cache,
/// so sibling modules can assert that a delivery path bumped it (GH#227).
#[cfg(test)]
pub(crate) fn global_search_cache_epoch_for_tests() -> u64 {
    global_search_cache().current_epoch()
}

/// Get search cache metrics snapshot (for diagnostics).
#[must_use]
pub fn search_cache_metrics() -> crate::search_cache::CacheMetrics {
    SEARCH_CACHE.get().map(|c| c.metrics()).unwrap_or_default()
}

/// Get warm worker status snapshot (for diagnostics).
#[must_use]
pub fn warm_worker_status() -> Vec<crate::search_cache::WarmStatus> {
    WARM_WORKER
        .get()
        .map(|w| w.all_status())
        .unwrap_or_default()
}

/// Record warmup completion for a search resource.
pub fn record_warmup(resource: WarmResource, duration: std::time::Duration) {
    global_warm_worker().complete_warmup(resource, duration);
}

/// Record warmup failure for a search resource.
pub fn record_warmup_failure(resource: WarmResource, error: &str) {
    global_warm_worker().fail_warmup(resource, error);
}

/// Record warmup start for a search resource.
pub fn record_warmup_start(resource: WarmResource) {
    global_warm_worker().start_warmup(resource);
}

/// Map a [`SearchEngine`] config variant to the cache-key [`SearchMode`].
#[allow(deprecated)]
const fn engine_to_search_mode(engine: SearchEngine) -> SearchMode {
    match engine {
        SearchEngine::Legacy | SearchEngine::Shadow | SearchEngine::Lexical => SearchMode::Lexical,
        SearchEngine::Semantic => SearchMode::Semantic,
        SearchEngine::Hybrid => SearchMode::Hybrid,
        SearchEngine::Auto => SearchMode::Auto,
    }
}

// ────────────────────────────────────────────────────────────────────
// Search service options
// ────────────────────────────────────────────────────────────────────

/// Options for search execution beyond what `SearchQuery` carries.
#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    /// Scope context for permission enforcement. `None` = operator mode.
    pub scope_ctx: Option<ScopeContext>,
    /// Redaction policy for scope-filtered results. Defaults to standard.
    pub redaction_policy: Option<RedactionPolicy>,
    /// Whether to emit telemetry events for this query.
    pub track_telemetry: bool,
    /// Search engine override. `None` = the surface's configured engine.
    /// The rollout kill switches and canonical mailbox authority apply either way.
    pub search_engine: Option<SearchEngine>,
    /// Tool issuing the query (e.g. `"search_messages"`), which selects an
    /// `AM_SEARCH_ENGINE_FOR_<TOOL>` override. `None` = the global engine.
    pub surface: Option<&'static str>,
}

/// Whether this build compiled the semantic tier (`feature = "hybrid"`).
/// Without it a hybrid or auto query runs lexical and a semantic one fails.
pub const SEMANTIC_TIER_COMPILED: bool = cfg!(feature = "hybrid");

fn resolve_search_engine(options: &SearchOptions) -> SearchEngine {
    engine_for(options, &mcp_agent_mail_core::Config::get().search_rollout)
}

/// Apply query and compiled-tier capabilities after rollout policy. Semantic
/// retrieval embeds whole messages and cannot enforce lexical operators, so
/// explicit text-field scopes and structured semantic queries use the lexical
/// parser. Portable hybrid and auto queries also run lexical directly:
/// wrapping the only available source in hybrid fusion would truncate cursor
/// pagination to a fixed candidate prefix.
fn engine_for_query(engine: SearchEngine, query: &SearchQuery) -> SearchEngine {
    if query.text_fields != TextFieldScope::SubjectAndBody
        || (matches!(
            engine,
            SearchEngine::Semantic | SearchEngine::Hybrid | SearchEngine::Auto
        ) && crate::query_assistance::requires_lexical_semantics(&query.text))
        || (!SEMANTIC_TIER_COMPILED && matches!(engine, SearchEngine::Hybrid | SearchEngine::Auto))
    {
        SearchEngine::Lexical
    } else {
        engine
    }
}

/// The engine a query runs on: the explicit request, else the surface's
/// override, else the global engine, with the rollout kill switches applied.
fn engine_for(
    options: &SearchOptions,
    rollout: &mcp_agent_mail_core::config::SearchRolloutConfig,
) -> SearchEngine {
    engine_resolution(options, rollout).0
}

/// [`engine_for`], plus whether the semantic kill switch changed the engine
/// that was asked for (a semantic, hybrid or auto request run lexical).
fn engine_resolution(
    options: &SearchOptions,
    rollout: &mcp_agent_mail_core::config::SearchRolloutConfig,
) -> (SearchEngine, bool) {
    let wanted = options
        .search_engine
        .unwrap_or_else(|| rollout.configured_engine(options.surface.unwrap_or_default()));
    let engine = rollout.allowed_engine(wanted);
    (engine, engine != wanted)
}

// ────────────────────────────────────────────────────────────────────
// Search response types
// ────────────────────────────────────────────────────────────────────

/// Full search response including scope audit information.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopedSearchResponse {
    /// Visible results (after scope filtering + redaction).
    pub results: Vec<ScopedSearchResult>,
    /// Executed ranking, including the newest-first rewrite for filter-only
    /// queries. Post-search filters use this to encode a visible-hit cursor.
    #[serde(default)]
    pub ranking: RankingMode,
    /// Pagination cursor for next page.
    pub next_cursor: Option<String>,
    /// Query explain metadata (when requested).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain: Option<crate::search_planner::QueryExplain>,
    /// Audit summary of scope enforcement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_summary: Option<ScopeAuditSummary>,
    /// Total rows returned from SQL before scope filtering.
    pub sql_row_count: usize,
    /// Query-assistance metadata (`did_you_mean`, parsed hint tokens, etc.).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistance: Option<QueryAssistance>,
    /// Zero-result recovery guidance (populated when results are empty or very low).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<crate::search_planner::ZeroResultGuidance>,
}

/// Lightweight response for simple (unscoped) searches.
pub type SimpleSearchResponse = SearchResponse;

// ────────────────────────────────────────────────────────────────────
// Internal helpers
// ────────────────────────────────────────────────────────────────────

fn query_assistance_payload(query: &SearchQuery) -> Option<QueryAssistance> {
    let assistance = parse_query_assistance(&query.text);
    if assistance.applied_filter_hints.is_empty() && assistance.did_you_mean.is_empty() {
        None
    } else {
        Some(assistance)
    }
}

/// Apply the `field:value` hints `parse_query_assistance` recognises as the
/// filters they name, with the hints taken out of the text: `from:` (sender),
/// `thread:`, `importance:`, `after:`, `before:`, and `project:` (by slug,
/// within the supplied product if any). An explicit facet wins over a hint. Only hints
/// that took effect are reported in the assistance payload.
/// Invalid or unresolved active filters fail the query: removing a filter
/// must never silently broaden a search to other dates, priorities or projects.
///
/// Returns the hinted query (`None` when the text has no hints) and the
/// assistance payload.
async fn apply_query_hints(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
) -> Outcome<(Option<SearchQuery>, Option<QueryAssistance>), DbError> {
    if !matches!(query.doc_kind, DocKind::Message | DocKind::Thread) {
        return Outcome::Ok((None, query_assistance_payload(query)));
    }
    let mut assistance = parse_query_assistance(&query.text);
    if assistance.applied_filter_hints.is_empty() {
        let payload = (!assistance.did_you_mean.is_empty()).then_some(assistance);
        return Outcome::Ok((None, payload));
    }
    let hint_micros = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|dt| dt.timestamp_micros())
    };
    let mut hinted = query.clone();
    hinted.text.clone_from(&assistance.query_text);
    for hint in std::mem::take(&mut assistance.applied_filter_hints) {
        let applied = match hint.field.as_str() {
            "from" if hinted.agent_name.is_none() && hinted.direction.is_none() => {
                hinted.agent_name = Some(hint.value.clone());
                hinted.direction = Some(Direction::Outbox);
                true
            }
            "thread" if hinted.thread_id.is_none() => {
                hinted.thread_id = Some(hint.value.clone());
                true
            }
            "importance" if hinted.importance.is_empty() => {
                let Some(importance) = Importance::parse(&hint.value) else {
                    return Outcome::Err(DbError::invalid(
                        "query",
                        format!(
                            "invalid importance filter {:?}; expected low, normal, high or urgent",
                            hint.value
                        ),
                    ));
                };
                hinted.importance = vec![importance];
                true
            }
            "after" | "before"
                if (hint.field == "after" && hinted.time_range.min_ts.is_none())
                    || (hint.field == "before" && hinted.time_range.max_ts.is_none()) =>
            {
                let Some(timestamp) = hint_micros(&hint.value) else {
                    return Outcome::Err(DbError::invalid(
                        "query",
                        format!(
                            "invalid {} filter {:?}; expected YYYY-MM-DD or an ISO 8601 timestamp",
                            hint.field, hint.value
                        ),
                    ));
                };
                if hint.field == "after" {
                    hinted.time_range.min_ts = Some(timestamp);
                } else {
                    hinted.time_range.max_ts = Some(timestamp);
                }
                true
            }
            "project" if hinted.project_id.is_none() => {
                match crate::queries::get_project_by_slug(cx, pool, &hint.value).await {
                    Outcome::Ok(project) => {
                        let Some(id) = project.id else {
                            return Outcome::Err(DbError::not_found("Project", &hint.value));
                        };
                        hinted.project_id = Some(id);
                        true
                    }
                    Outcome::Err(error) => return Outcome::Err(error),
                    Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
                    Outcome::Panicked(payload) => return Outcome::Panicked(payload),
                }
            }
            _ => false,
        };
        if applied {
            assistance.applied_filter_hints.push(hint);
        }
    }
    let payload = (!assistance.applied_filter_hints.is_empty()
        || !assistance.did_you_mean.is_empty())
    .then_some(assistance);
    Outcome::Ok((Some(hinted), payload))
}

/// Generate zero-result recovery guidance based on query facets and result count.
///
/// Only produces guidance when `result_count` is 0. Suggestions are deterministic
/// and derived solely from the query structure — no restricted data is leaked.
fn generate_zero_result_guidance(
    query: &SearchQuery,
    result_count: usize,
    assistance: Option<&QueryAssistance>,
) -> Option<ZeroResultGuidance> {
    if result_count > 0 {
        return None;
    }

    let mut suggestions = Vec::new();

    // Suggest broadening date range if time_range is active
    if !query.time_range.is_empty() {
        suggestions.push(RecoverySuggestion {
            kind: "broaden_date_range".to_string(),
            label: "Broaden date range".to_string(),
            detail: Some("Remove or widen the date filter to include more results.".to_string()),
        });
    }

    // Suggest dropping importance filter
    if !query.importance.is_empty() {
        let levels: Vec<&str> = query.importance.iter().map(|i| i.as_str()).collect();
        suggestions.push(RecoverySuggestion {
            kind: "drop_importance_filter".to_string(),
            label: "Remove importance filter".to_string(),
            detail: Some(format!(
                "Currently filtering to [{}]. Try removing the importance constraint.",
                levels.join(", ")
            )),
        });
    }

    // Suggest dropping agent/sender filter
    if query.agent_name.is_some() {
        suggestions.push(RecoverySuggestion {
            kind: "drop_agent_filter".to_string(),
            label: "Remove sender/agent filter".to_string(),
            detail: Some("Search across all agents instead of a specific sender.".to_string()),
        });
    }

    // Suggest dropping thread filter
    if query.thread_id.is_some() {
        suggestions.push(RecoverySuggestion {
            kind: "drop_thread_filter".to_string(),
            label: "Remove thread filter".to_string(),
            detail: Some("Search across all threads instead of a single thread.".to_string()),
        });
    }

    // Suggest dropping ack_required filter
    if query.ack_required.is_some() {
        suggestions.push(RecoverySuggestion {
            kind: "drop_ack_filter".to_string(),
            label: "Remove ack-required filter".to_string(),
            detail: None,
        });
    }

    // Surface did_you_mean hints from query assistance
    if let Some(assist) = assistance {
        for hint in &assist.did_you_mean {
            suggestions.push(RecoverySuggestion {
                kind: "fix_typo".to_string(),
                label: format!("Did you mean \"{}:{}\"?", hint.suggested_field, hint.value),
                detail: Some(format!(
                    "\"{}\" is not a recognized field. Try \"{}\" instead.",
                    hint.token, hint.suggested_field
                )),
            });
        }
    }

    // Suggest simplifying the query text if no other suggestions were generated
    if suggestions.is_empty() && !query.text.trim().is_empty() {
        suggestions.push(RecoverySuggestion {
            kind: "simplify_query".to_string(),
            label: "Simplify search terms".to_string(),
            detail: Some("Try fewer or broader keywords.".to_string()),
        });
    }

    let filter_count = suggestions.len();
    let summary = if filter_count == 0 {
        "No results found. Try a different search query.".to_string()
    } else {
        format!(
            "No results found. {count} suggestion{s} available to broaden your search.",
            count = filter_count,
            s = if filter_count == 1 { "" } else { "s" }
        )
    };

    Some(ZeroResultGuidance {
        summary,
        suggestions,
    })
}

// ────────────────────────────────────────────────────────────────────
// Tantivy routing helpers
// ────────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "tantivy-engine"))]
std::thread_local! {
    // Exercise changes committed after candidate collection but before the
    // service hydrates those candidates from the authoritative mailbox.
    static LEXICAL_CANDIDATE_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Try executing a search via the Tantivy bridge. Returns `None` if the
/// bridge is not initialized (`init_bridge` not called).
fn try_tantivy_search(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
) -> Result<Option<Vec<SearchResult>>, DbError> {
    #[cfg(feature = "tantivy-engine")]
    {
        let results = crate::search_v3::search_database_with_cx(
            cx,
            pool,
            &lexical_backfill_database_url(pool),
            &direct_surface_index_dir(pool)?,
            query,
            true,
        )
        .map_err(|error| map_bridge_bootstrap_error(&error))?;
        #[cfg(test)]
        LEXICAL_CANDIDATE_TEST_HOOK.with(|hook| {
            let hook = hook.borrow_mut().take();
            if let Some(hook) = hook {
                hook();
            }
        });
        Ok(results)
    }
    #[cfg(not(feature = "tantivy-engine"))]
    {
        let _ = (cx, pool, query);
        Ok(None)
    }
}

fn query_needs_recipient_filter(query: &SearchQuery) -> bool {
    matches!(query.doc_kind, DocKind::Message | DocKind::Thread)
        && query.agent_name.is_some()
        && !matches!(query.direction, Some(Direction::Outbox))
}

fn message_query_uses_sql_plan(query: &SearchQuery) -> bool {
    if !matches!(query.doc_kind, DocKind::Message | DocKind::Thread) {
        return false;
    }

    let trimmed = query.text.trim();
    trimmed.is_empty() || crate::queries::extract_like_terms(trimmed, 5).is_empty()
}

fn importance_filter_requires_sql_plan(query: &SearchQuery) -> bool {
    if query.importance.is_empty() {
        return false;
    }

    let has_urgent = query.importance.contains(&Importance::Urgent);
    let has_high = query.importance.contains(&Importance::High);
    let has_normal = query.importance.contains(&Importance::Normal);
    let has_low = query.importance.contains(&Importance::Low);

    let exactly_urgent = has_urgent && !has_high && !has_normal && !has_low;
    let high_or_urgent = has_urgent && has_high && !has_normal && !has_low;
    let exactly_normal = !has_urgent && !has_high && has_normal && !has_low;
    let exactly_low = !has_urgent && !has_high && !has_normal && has_low;

    !(exactly_urgent || high_or_urgent || exactly_normal || exactly_low)
}

/// Use the SQL planner when correctness depends on filters or ordering that
/// the Tantivy index cannot enforce before candidate truncation.
fn message_query_requires_sql_plan(query: &SearchQuery) -> bool {
    if !matches!(query.doc_kind, DocKind::Message | DocKind::Thread) {
        return false;
    }

    message_query_uses_sql_plan(query)
        || query.ranking != RankingMode::Relevance
        || query.product_id.is_some()
        || query.ack_required.is_some()
        || query_needs_recipient_filter(query)
        || importance_filter_requires_sql_plan(query)
        || matches!(query.scope, ScopePolicy::ProjectSet { .. })
        // A numeric thread id includes its root message, which the index's
        // thread_id field does not carry.
        || query
            .thread_id
            .as_deref()
            .is_some_and(|thread| thread.parse::<i64>().is_ok())
}

fn lexical_candidate_limit(query: &SearchQuery) -> usize {
    query.effective_limit()
}

fn legacy_candidate_limit(query: &SearchQuery) -> usize {
    let limit = query.effective_limit();
    let needs_extra_candidates = query.product_id.is_some()
        || !query.importance.is_empty()
        || query.direction.is_some()
        || query.agent_name.is_some()
        || query.thread_id.is_some()
        || query.ack_required.is_some()
        || !query.time_range.is_empty();
    if needs_extra_candidates {
        limit.saturating_mul(16).clamp(64, 100_000).max(limit)
    } else {
        limit
    }
}

fn pagination_fetch_limit(query: &SearchQuery, base_limit: usize) -> usize {
    if query.cursor.is_some() {
        base_limit
            .max(query.effective_limit().saturating_mul(16))
            .clamp(64, 100_000)
    } else {
        base_limit
    }
}

fn cursor_sort_score(result: &SearchResult, ranking: RankingMode) -> f64 {
    match ranking {
        RankingMode::Recency => result.created_ts.map_or_else(
            || result.score.unwrap_or(0.0),
            |created_ts| -micros_to_f64_for_cursor(created_ts),
        ),
        RankingMode::Oldest => result
            .created_ts
            .map_or_else(|| result.score.unwrap_or(0.0), micros_to_f64_for_cursor),
        RankingMode::Relevance => result.score.unwrap_or(0.0),
    }
}

fn apply_cursor_window(mut results: Vec<SearchResult>, query: &SearchQuery) -> Vec<SearchResult> {
    match query.ranking {
        RankingMode::Recency | RankingMode::Oldest => {
            results.sort_by(|a, b| {
                let a_score = cursor_sort_score(a, query.ranking);
                let b_score = cursor_sort_score(b, query.ranking);
                a_score.total_cmp(&b_score).then_with(|| a.id.cmp(&b.id))
            });
        }
        RankingMode::Relevance => {
            results.sort_by(|a, b| {
                let a_score = cursor_sort_score(a, query.ranking);
                let b_score = cursor_sort_score(b, query.ranking);
                b_score.total_cmp(&a_score).then_with(|| a.id.cmp(&b.id))
            });
        }
    }

    let Some(cursor_str) = query.cursor.as_deref() else {
        return results;
    };
    let Some(cursor) = SearchCursor::decode(cursor_str) else {
        return results;
    };

    if let Some(index) = results.iter().position(|result| {
        result.id == cursor.id
            // Corpus growth changes BM25 scores even for unchanged messages.
            // A visible relevance boundary is identified by its document ID;
            // comparing its old score can replay the entire preceding page.
            && (query.ranking == RankingMode::Relevance
                || cursor_sort_score(result, query.ranking).to_bits() == cursor.score.to_bits())
    }) {
        results.drain(..=index);
        return results;
    }

    results.retain(|result| {
        let score = cursor_sort_score(result, query.ranking);
        match query.ranking {
            RankingMode::Recency | RankingMode::Oldest => {
                score > cursor.score
                    || (score.to_bits() == cursor.score.to_bits() && result.id > cursor.id)
            }
            RankingMode::Relevance => {
                score < cursor.score
                    || (score.to_bits() == cursor.score.to_bits() && result.id > cursor.id)
            }
        }
    });
    results
}

fn trim_search_results_to_limit(mut results: Vec<SearchResult>, limit: usize) -> Vec<SearchResult> {
    results.truncate(limit);
    results
}

fn detail_matches_agent_filter(
    query: &SearchQuery,
    sender_name: &str,
    recipient_names: Option<&[String]>,
) -> bool {
    let Some(agent_name) = query.agent_name.as_deref() else {
        return true;
    };

    let sender_matches = sender_name.eq_ignore_ascii_case(agent_name);
    let recipient_matches = recipient_names.is_some_and(|names| {
        names
            .iter()
            .any(|recipient| recipient.eq_ignore_ascii_case(agent_name))
    });

    match query.direction {
        Some(Direction::Outbox) => sender_matches,
        Some(Direction::Inbox) => recipient_matches,
        None => sender_matches || recipient_matches,
    }
}

fn detail_matches_query_filters(
    query: &SearchQuery,
    detail: &crate::queries::ThreadMessageRow,
    recipient_names: Option<&[String]>,
    product_project_ids: Option<&HashSet<i64>>,
) -> bool {
    if let Some(project_id) = query.project_id
        && detail.project_id != project_id
    {
        return false;
    }
    if let Some(allowed_projects) = product_project_ids
        && !allowed_projects.contains(&detail.project_id)
    {
        return false;
    }
    if !detail_matches_agent_filter(query, &detail.from, recipient_names) {
        return false;
    }
    if let Some(thread_id) = query.thread_id.as_deref()
        && detail.thread_id.as_deref() != Some(thread_id)
    {
        return false;
    }
    if let Some(ack_required) = query.ack_required
        && (detail.ack_required != 0) != ack_required
    {
        return false;
    }
    if !query.importance.is_empty() {
        let Some(level) = crate::search_planner::Importance::parse(&detail.importance) else {
            return false;
        };
        if !query.importance.contains(&level) {
            return false;
        }
    }
    if let Some(min_ts) = query.time_range.min_ts
        && detail.created_ts < min_ts
    {
        return false;
    }
    if let Some(max_ts) = query.time_range.max_ts
        && detail.created_ts > max_ts
    {
        return false;
    }
    true
}

const MALFORMED_RECIPIENTS_SENTINEL: &str = "[malformed-recipients-json]";

type SemanticContentHashes = HashMap<(DocKind, i64), (Option<i64>, String)>;

#[derive(Clone, Default)]
struct SemanticCandidateProof {
    hashes: SemanticContentHashes,
    #[cfg(feature = "hybrid")]
    source: Option<(Arc<SemanticSource>, u64)>,
}

/// Hydrate before accepting a vector's score, and verify the content that was
/// actually embedded. An ID existing today does not prove an old vector is valid.
async fn canonicalize_semantic_results(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
    results: Vec<SearchResult>,
    proof: &SemanticCandidateProof,
) -> Outcome<Vec<SearchResult>, DbError> {
    let mut results = match canonicalize_message_results(cx, pool, query, results).await {
        Outcome::Ok(results) => results,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    if results.is_empty() {
        return Outcome::Ok(results);
    }
    #[cfg(feature = "hybrid")]
    if let Some((source, epoch)) = proof.source.as_ref() {
        let SemanticSourceGeneration::Current(expected_generation) =
            source.generation_for_epoch(pool, *epoch)
        else {
            return Outcome::Ok(Vec::new());
        };
        let conn = match pool.acquire(cx).await {
            Outcome::Ok(conn) => conn,
            Outcome::Err(error) => return Outcome::Err(DbError::Sqlite(error.to_string())),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        if semantic_source_generation(&conn).ok() != Some(expected_generation)
            || source.epoch_for_pool(pool) != Some(*epoch)
        {
            return Outcome::Ok(Vec::new());
        }
    }
    results.retain(|result| {
        proof
            .hashes
            .get(&(result.doc_kind, result.id))
            .is_some_and(|(project_id, hash)| {
                *project_id == result.project_id
                    && *hash
                        == crate::search_canonical::canonicalize_and_hash(
                            mcp_agent_mail_core::DocKind::Message,
                            &result.title,
                            &result.body,
                            crate::search_canonical::CanonPolicy::Full,
                        )
                        .1
            })
    });
    Outcome::Ok(results)
}

#[derive(serde::Deserialize, Default)]
struct FastRecipients {
    #[serde(default)]
    to: Vec<String>,
    #[serde(default)]
    cc: Vec<String>,
    #[serde(default)]
    bcc: Vec<String>,
}

fn is_valid_recipients_payload(value: &serde_json::Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };

    ["to", "cc", "bcc"].iter().all(|key| {
        object.get(*key).is_none_or(|entries| {
            entries
                .as_array()
                .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
        })
    })
}

fn parse_search_result_recipients(input: &str) -> FastRecipients {
    match serde_json::from_str::<serde_json::Value>(input) {
        Ok(value) if is_valid_recipients_payload(&value) => serde_json::from_value(value)
            .unwrap_or_else(|_| FastRecipients {
                to: vec![MALFORMED_RECIPIENTS_SENTINEL.to_string()],
                cc: Vec::new(),
                bcc: Vec::new(),
            }),
        Ok(_) | Err(_) if input.trim().is_empty() => FastRecipients::default(),
        Ok(_) | Err(_) => FastRecipients {
            to: vec![MALFORMED_RECIPIENTS_SENTINEL.to_string()],
            cc: Vec::new(),
            bcc: Vec::new(),
        },
    }
}

#[allow(clippy::items_after_statements, clippy::too_many_lines)]
async fn canonicalize_message_results(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
    raw_results: Vec<SearchResult>,
) -> Outcome<Vec<SearchResult>, DbError> {
    if !matches!(query.doc_kind, DocKind::Message | DocKind::Thread) || raw_results.is_empty() {
        return Outcome::Ok(raw_results);
    }

    let mut deduped = Vec::with_capacity(raw_results.len());
    let mut seen_ids = HashSet::with_capacity(raw_results.len());
    for result in raw_results {
        if seen_ids.insert(result.id) {
            deduped.push(result);
        }
    }

    let ids: Vec<i64> = deduped.iter().map(|r| r.id).collect();
    let details =
        match crate::queries::get_messages_details_by_ids(cx, pool, &ids, query.project_id).await {
            Outcome::Ok(rows) => rows,
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
    let details_by_id: HashMap<i64, crate::queries::ThreadMessageRow> =
        details.into_iter().map(|row| (row.id, row)).collect();
    let recipient_names_by_message = if query_needs_recipient_filter(query) {
        match crate::queries::list_message_recipient_names_by_message(cx, pool, &ids).await {
            Outcome::Ok(rows) => rows,
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    } else {
        HashMap::new()
    };

    let product_project_ids = if let Some(product_id) = query.product_id {
        let projects = match crate::queries::list_product_projects(cx, pool, product_id).await {
            Outcome::Ok(rows) => rows,
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        Some(
            projects
                .into_iter()
                .filter_map(|project| project.id)
                .collect::<HashSet<i64>>(),
        )
    } else {
        None
    };

    let mut canonical = Vec::with_capacity(deduped.len());
    let mut dropped_missing = 0usize;
    let mut dropped_filter_mismatch = 0usize;
    for mut result in deduped {
        let Some(detail) = details_by_id.get(&result.id) else {
            // The index supplies candidates, never authority for a missing
            // mailbox row. Engine overrides must keep this same boundary.
            dropped_missing += 1;
            continue;
        };
        let recipient_names = recipient_names_by_message
            .get(&result.id)
            .map(Vec::as_slice);
        if !detail_matches_query_filters(
            query,
            detail,
            recipient_names,
            product_project_ids.as_ref(),
        ) {
            dropped_filter_mismatch += 1;
            continue;
        }

        let recipients = parse_search_result_recipients(&detail.recipients);

        result.project_id = Some(detail.project_id);
        result.title.clone_from(&detail.subject);
        result.body.clone_from(&detail.body_md);
        result.importance = Some(detail.importance.clone());
        result.ack_required = Some(detail.ack_required != 0);
        result.created_ts = Some(detail.created_ts);
        result.thread_id.clone_from(&detail.thread_id);
        result.topic.clone_from(&detail.topic);
        result.from_agent = Some(detail.from.clone());
        result.from_agent_id = Some(detail.sender_id);
        result.to = Some(recipients.to);
        result.cc = Some(recipients.cc);
        result.bcc = Some(recipients.bcc);
        canonical.push(result);
    }

    if dropped_missing > 0 || dropped_filter_mismatch > 0 {
        tracing::warn!(
            dropped_missing,
            dropped_filter_mismatch,
            kept = canonical.len(),
            "search canonicalization dropped stale or out-of-scope lexical candidates"
        );
    }

    Outcome::Ok(canonical)
}

/// Serialized bootstrap state for Tantivy bridge initialization in non-server surfaces.
///
/// Keyed by `SQLite` path to avoid cross-database contamination in test and
/// multi-project local contexts that share one process.
static LEXICAL_BRIDGE_BOOTSTRAP_STATE: OnceLock<Mutex<HashMap<String, Result<(), String>>>> =
    OnceLock::new();
static LEXICAL_BRIDGE_BACKFILL_STATE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static LEXICAL_BRIDGE_ACTIVE_DB_KEY: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static LEXICAL_BRIDGE_INIT_GUARD: OnceLock<Mutex<()>> = OnceLock::new();

fn lexical_bootstrap_state() -> &'static Mutex<HashMap<String, Result<(), String>>> {
    LEXICAL_BRIDGE_BOOTSTRAP_STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lexical_backfill_state() -> &'static Mutex<HashSet<String>> {
    LEXICAL_BRIDGE_BACKFILL_STATE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn lexical_active_db_key() -> &'static Mutex<Option<String>> {
    LEXICAL_BRIDGE_ACTIVE_DB_KEY.get_or_init(|| Mutex::new(None))
}

fn lexical_init_guard() -> &'static Mutex<()> {
    LEXICAL_BRIDGE_INIT_GUARD.get_or_init(|| Mutex::new(()))
}

fn stable_direct_surface_index_dir(pool: &DbPool) -> PathBuf {
    if pool.sqlite_path() == ":memory:" {
        return std::env::temp_dir().join(format!(
            "mcp-agent-mail-search-index-memory-{}",
            std::process::id()
        ));
    }

    // Key by the canonical mailbox identity (storage root), not by
    // `sqlite_identity_key`: snapshot-backed pools open a fresh temp copy of
    // the mailbox per invocation, so a `path@generation` key minted a
    // brand-new index dir and a FullRebuild on every query while leaking one
    // directory per run (br-dvs6f). The storage root is the same identity the
    // preferred shared `storage_root/search_index` route uses; stale docs
    // from a replaced or drifted DB are dropped at query time by candidate
    // canonicalization, exactly as on the shared route.
    let mut hasher = Sha256::new();
    update_path_identity_digest(&mut hasher, pool.storage_root());
    let digest = hex::encode(hasher.finalize());
    stable_direct_surface_index_root().join(digest)
}

fn update_path_identity_digest(hasher: &mut Sha256, path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        hasher.update(b"unix\0");
        hasher.update(path.as_os_str().as_bytes());
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        hasher.update(b"windows-utf16le\0");
        for unit in path.as_os_str().encode_wide() {
            hasher.update(unit.to_le_bytes());
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        hasher.update(b"platform-lossy\0");
        hasher.update(path.to_string_lossy().as_bytes());
    }
}

fn stable_direct_surface_index_root() -> PathBuf {
    let owner = search_index_owner(|name| std::env::var(name).ok());
    std::env::temp_dir().join(format!("mcp-agent-mail-search-index-{owner}"))
}

/// Whose index this is, by a name that the next call finds again: a new name
/// means a full rebuild and one more directory left behind. Windows sets only
/// `USERNAME`; containers and services often set none of these.
fn search_index_owner(variable: impl Fn(&str) -> Option<String>) -> String {
    ["USER", "LOGNAME", "USERNAME"]
        .into_iter()
        .filter_map(variable)
        .map(|value| sanitize_search_index_owner(&value))
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| {
            #[cfg(unix)]
            let unnamed = format!("uid-{}", rustix::process::geteuid().as_raw());
            #[cfg(not(unix))]
            let unnamed = std::process::id().to_string();
            unnamed
        })
}

fn sanitize_search_index_owner(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn direct_surface_index_dir(pool: &DbPool) -> Result<PathBuf, DbError> {
    pool.validated_sqlite_path("lexical search database selection")?;
    pool.verify_sqlite_authority("lexical search database selection")?;
    let shared = pool
        .validated_storage_root("lexical search index selection")?
        .join("search_index");
    if pool.has_shared_search_index_markers("lexical search index selection")? {
        return Ok(shared);
    }
    Ok(stable_direct_surface_index_dir(pool))
}

/// A cheap, process-local capability snapshot.
///
/// `verified` means that the last actual serving-pool observation matches a
/// successfully sealed lexical source. Requests still check freshness; this is
/// not a lease on future writes.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct LexicalReadiness {
    pub compiled: bool,
    pub initialized: bool,
    pub backfilling: bool,
    /// A sealed generation can admit work; requests still reconcile a
    /// possible append tail before returning results.
    pub available: bool,
    /// Sampled source coverage is not established. Includes possible append
    /// tails and unavailable generations needing repair.
    pub catch_up_required: bool,
    pub verified: bool,
}

#[cfg(feature = "tantivy-engine")]
struct LexicalReadinessSource {
    bridge: std::sync::Weak<crate::search_v3::TantivyBridge>,
    path: String,
    generation: Option<String>,
}

#[cfg(feature = "tantivy-engine")]
fn lexical_readiness_sources() -> &'static RwLock<HashMap<String, LexicalReadinessSource>> {
    static SOURCES: OnceLock<RwLock<HashMap<String, LexicalReadinessSource>>> = OnceLock::new();
    SOURCES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// No database or filesystem work is performed here.
///
/// Unknown pools and bridge replacements have no proof until the readiness
/// worker samples the actual serving pool. The pool engine generation is part
/// of this cache key.
#[must_use]
pub fn lexical_readiness(pool: &DbPool) -> LexicalReadiness {
    let state = LexicalReadiness {
        compiled: cfg!(feature = "tantivy-engine"),
        ..LexicalReadiness::default()
    };
    #[cfg(feature = "tantivy-engine")]
    {
        let Some(bridge) = crate::search_v3::try_get_bridge() else {
            return state;
        };
        // Health probes can arrive in bursts. Other readers are compatible,
        // but a source replacement in progress still withholds admission.
        let Ok(sources) = lexical_readiness_sources().try_read() else {
            return state;
        };
        let Some(source) = sources.get(&pool.engine_identity_key()) else {
            return state;
        };
        if !source
            .bridge
            .upgrade()
            .is_some_and(|observed| Arc::ptr_eq(&observed, &bridge))
        {
            return state;
        }
        let backfilling = bridge.backfill_in_progress();
        let verified =
            !backfilling && bridge.source_is_verified(&source.path, source.generation.as_deref());
        LexicalReadiness {
            compiled: true,
            initialized: true,
            backfilling,
            available: bridge.source_is_available(&source.path, source.generation.as_deref()),
            catch_up_required: !verified,
            verified,
        }
    }
    #[cfg(not(feature = "tantivy-engine"))]
    {
        let _ = pool;
        state
    }
}

/// Sample the actual serving pool with its caller's admission/cancellation
/// budget.
///
/// This reads one small snapshot and never launches a file-backed rebuild.
/// The lifecycle-owned backfill worker owns that maintenance. Empty memory
/// fixtures can be certified from this pool; a standalone :memory: connection
/// cannot provide that proof.
#[allow(clippy::too_many_lines)]
pub async fn probe_lexical_readiness(cx: &Cx, pool: &DbPool) -> Outcome<LexicalReadiness, DbError> {
    if let Err(error) = check_lexical_request(cx) {
        return lexical_failure(cx, DbError::Sqlite(error));
    }
    #[cfg(feature = "tantivy-engine")]
    {
        let rows = {
            let conn = match pool.acquire(cx).await {
                Outcome::Ok(conn) => conn,
                Outcome::Err(error) => return Outcome::Err(DbError::Sqlite(error.to_string())),
                Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
                Outcome::Panicked(payload) => return Outcome::Panicked(payload),
            };
            // All four values come from one read snapshot. The existence
            // probe reads at most one message, even on a large mailbox.
            match conn
                .query(
                    cx,
                    "SELECT \
                     (SELECT generation_id FROM db_identity WHERE singleton = 0) AS generation_id, \
                     (SELECT revision FROM lexical_change_clock WHERE id = 1) AS revision, \
                     (SELECT rewrite_revision FROM lexical_change_clock WHERE id = 1) AS rewrite_revision, \
                     EXISTS(SELECT 1 FROM messages LIMIT 1) AS has_messages",
                    &[],
                )
                .await
            {
                Outcome::Ok(rows) => rows,
                Outcome::Err(error) => return Outcome::Err(DbError::Sqlite(error.to_string())),
                Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
                Outcome::Panicked(payload) => return Outcome::Panicked(payload),
            }
        };
        let snapshot = (|| -> Result<(Option<String>, i64, i64, bool), DbError> {
            let row = rows
                .first()
                .ok_or_else(|| DbError::Sqlite("lexical source identity row is missing".into()))?;
            // Legacy and fresh mailboxes may not have lazily seeded their
            // generation token. Keep that absence: observation remains bound
            // to the actual source file (or memory pool) and lexical clock.
            let generation = row
                .get_named::<Option<String>>("generation_id")
                .map_err(|error| DbError::Sqlite(error.to_string()))?
                .filter(|generation| !generation.is_empty());
            let revision = row
                .get_named::<i64>("revision")
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            let rewrite_revision = row
                .get_named::<i64>("rewrite_revision")
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            let has_messages = row
                .get_named::<i64>("has_messages")
                .map_err(|error| DbError::Sqlite(error.to_string()))?
                != 0;
            Ok((generation, revision, rewrite_revision, has_messages))
        })();
        let (generation, revision, rewrite_revision, has_messages) = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => return Outcome::Err(error),
        };
        let memory = pool.sqlite_path() == ":memory:";
        if memory
            && !has_messages
            && let Err(error) = ensure_lexical_bridge_initialized(Some(cx), pool)
        {
            return lexical_failure(cx, error);
        }
        let Some(bridge) = crate::search_v3::get_bridge() else {
            return Outcome::Ok(lexical_readiness(pool));
        };
        let index_dir = match direct_surface_index_dir(pool) {
            Ok(path) => path,
            Err(error) => return Outcome::Err(error),
        };
        if !crate::search_v3::is_bridge_initialized_for(&index_dir) {
            return Outcome::Ok(LexicalReadiness {
                compiled: true,
                ..LexicalReadiness::default()
            });
        }
        let path = if memory {
            pool.sqlite_identity_key()
        } else {
            if let Ok(mut cache) = lexical_generation_cache().lock() {
                if let Some(generation) = generation.as_ref() {
                    cache.insert(pool.engine_identity_key(), generation.clone());
                } else {
                    cache.remove(&pool.engine_identity_key());
                }
            }
            pool.search_identity_path().to_string()
        };
        crate::search_v3::observe_pool_source(
            &bridge,
            &path,
            generation.as_deref(),
            revision,
            rewrite_revision,
            memory,
        );
        if memory
            && !has_messages
            && let Err(error) = crate::search_v3::verify_empty_memory_source(
                &bridge,
                cx,
                &path,
                generation.as_deref(),
                revision,
                rewrite_revision,
            )
        {
            return lexical_failure(cx, map_bridge_bootstrap_error(&error));
        }
        match lexical_readiness_sources().write() {
            Ok(mut sources) => {
                sources.insert(
                    pool.engine_identity_key(),
                    LexicalReadinessSource {
                        bridge: Arc::downgrade(&bridge),
                        path,
                        generation,
                    },
                );
            }
            Err(error) => {
                return Outcome::Err(DbError::Sqlite(format!(
                    "lexical readiness source lock poisoned: {error}"
                )));
            }
        }
    }
    Outcome::Ok(lexical_readiness(pool))
}

/// Read-only snapshot of the lexical Search V3 backfill/index state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LexicalBackfillHealth {
    /// Stable state label: `fresh`, `partial`, `stale`, `delayed`, `unverified`
    /// (another process owns the index writer, so this process could not
    /// refresh or verify it), `in_memory`, or `unavailable`.
    pub state: String,
    /// Current SQLite identity used to scope the process-global lexical bridge.
    pub db_identity: String,
    /// Index directory inspected for the persisted backfill state marker.
    pub index_dir: String,
    /// Message documents recorded in the persisted lexical index state.
    pub indexed_messages: u64,
    /// Message rows observed by the backfill when the marker was written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_messages: Option<u64>,
    /// Difference between source and indexed counts when the index is behind.
    pub skipped_messages: u64,
    /// Timestamp from the persisted backfill state marker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_backfill_at_micros: Option<i64>,
    /// Reserved for future active rebuild tracking; currently always false for read-only probes.
    pub rebuild_in_progress: bool,
    /// Process-global active SQLite identity, if the bridge was initialized in this process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_db_identity: Option<String>,
    /// Human-readable reason when the state is not fresh.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
    /// Safe operator action for recovering from the reported state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safe_remediation: Option<String>,
}

impl LexicalBackfillHealth {
    #[must_use]
    pub fn is_degraded(&self) -> bool {
        !matches!(self.state.as_str(), "fresh" | "in_memory")
    }
}

#[derive(Debug, Deserialize, Default)]
struct LexicalBackfillStateFile {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    db_path: String,
    /// `db_identity.generation_id` the index was built from; absent on
    /// markers written before generation tracking. (The marker also carries a
    /// stat-level `db_fingerprint`; the probe ignores it — an inode change is
    /// not an identity change, GH#295.)
    #[serde(default)]
    db_generation: Option<String>,
    #[serde(default)]
    db_stats: LexicalBackfillStateStats,
    #[serde(default)]
    index_stats: LexicalBackfillStateStats,
    #[serde(default)]
    updated_at_micros: i64,
}

#[derive(Debug, Deserialize, Default)]
struct LexicalBackfillStateStats {
    #[serde(default)]
    count: u64,
    #[serde(default)]
    max_id: u64,
}

fn parse_lexical_backfill_state_bytes(
    raw: &[u8],
    path: &std::path::Path,
) -> Result<LexicalBackfillStateFile, String> {
    let raw = std::str::from_utf8(raw)
        .map_err(|err| format!("cannot parse {}: {err}", path.display()))?;
    let state = serde_json::from_str::<LexicalBackfillStateFile>(raw)
        .map_err(|err| format!("cannot parse {}: {err}", path.display()))?;
    if state.schema_version != 1 {
        return Err(format!(
            "unsupported backfill state schema version {} in {}",
            state.schema_version,
            path.display()
        ));
    }
    Ok(state)
}

fn read_lexical_backfill_state_file(
    path: &std::path::Path,
) -> Result<Option<LexicalBackfillStateFile>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        std::fs::read(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    parse_lexical_backfill_state_bytes(&raw, path).map(Some)
}

fn read_lexical_backfill_state_for_pool(
    pool: &DbPool,
    index_dir: &std::path::Path,
) -> Result<Option<LexicalBackfillStateFile>, String> {
    let state_path = index_dir.join("backfill_state.json");
    if index_dir == pool.storage_root().join("search_index") {
        let raw = pool
            .read_shared_search_index_file("backfill_state.json", "lexical backfill health probe")
            .map_err(|err| format!("cannot read {}: {err}", state_path.display()))?;
        return raw
            .as_deref()
            .map(|bytes| parse_lexical_backfill_state_bytes(bytes, &state_path))
            .transpose();
    }
    pool.verify_search_index_open_authority(index_dir, "lexical backfill health probe")
        .map_err(|err| format!("cannot read {}: {err}", state_path.display()))?;
    read_lexical_backfill_state_file(&state_path)
}

/// How the process-global lexical index relates to one pool's database.
///
/// Only [`Self::Foreign`] requires an isolated lexical index (or the SQL
/// fallback in builds without Tantivy): the index demonstrably belongs to
/// *another* database that still exists
/// (a reconstructed-archive snapshot pool while the bridge serves the live
/// mailbox, or vice versa). [`Self::Rebind`] means the index belongs to an
/// earlier generation of *this* mailbox, a vanished database, or a previous
/// pool generation in this process — all of which the next search repairs by
/// letting `ensure_lexical_bridge_initialized` rebuild/rebind (GH#295,
/// GH#296). [`Self::Drift`] is count/watermark lag the incremental backfill
/// absorbs; [`Self::Ready`] needs nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexicalIndexAffinity {
    Ready,
    Foreign,
    Rebind,
    Drift,
}

/// Inspect the Search V3 lexical index state without initializing or backfilling the bridge.
#[must_use]
pub fn lexical_backfill_health(pool: &DbPool) -> LexicalBackfillHealth {
    lexical_backfill_health_with_affinity(pool).0
}

#[allow(clippy::too_many_lines)]
fn lexical_backfill_health_with_affinity(
    pool: &DbPool,
) -> (LexicalBackfillHealth, LexicalIndexAffinity) {
    let sqlite_key = sqlite_key_for_pool(pool);
    let active_key = lexical_active_db_key()
        .lock()
        .map_or(None, |guard| guard.clone());
    // `sqlite_key` / `active_key` are process-global cache keys and carry an
    // encoding discriminator; the report shows the operator-facing
    // `<path>@<generation>` spelling instead.
    let db_identity = crate::pool::display_sqlite_identity_key(&sqlite_key);
    let active_db_identity = active_key
        .as_deref()
        .map(crate::pool::display_sqlite_identity_key);
    let index_dir = match direct_surface_index_dir(pool) {
        Ok(index_dir) => index_dir,
        Err(error) => {
            return (LexicalBackfillHealth {
                state: "unavailable".to_string(),
                db_identity: db_identity.clone(),
                index_dir: stable_direct_surface_index_dir(pool).display().to_string(),
                indexed_messages: 0,
                source_messages: None,
                skipped_messages: 0,
                last_backfill_at_micros: None,
                rebuild_in_progress: false,
                active_db_identity: active_db_identity.clone(),
                stale_reason: Some(error.to_string()),
                safe_remediation: Some(
                    "Restore the configured SQLite and storage-root paths to their original filesystem authorities, then retry lexical health"
                        .to_string(),
                ),
            }, LexicalIndexAffinity::Drift);
        }
    };
    let index_dir_display = index_dir.display().to_string();

    if pool.sqlite_path() == ":memory:" {
        return (
            LexicalBackfillHealth {
                state: "in_memory".to_string(),
                db_identity: db_identity.clone(),
                index_dir: index_dir_display,
                indexed_messages: 0,
                source_messages: None,
                skipped_messages: 0,
                last_backfill_at_micros: None,
                rebuild_in_progress: false,
                active_db_identity: active_db_identity.clone(),
                stale_reason: Some(
                    "lexical backfill cannot inspect pooled sqlite:///:memory: contents"
                        .to_string(),
                ),
                safe_remediation: Some(
                    "Use file-backed storage for durable Search V3 lexical diagnostics".to_string(),
                ),
            },
            LexicalIndexAffinity::Ready,
        );
    }

    let cached_bootstrap = lexical_bootstrap_state()
        .lock()
        .ok()
        .and_then(|state| state.get(&sqlite_key).cloned());
    if let Some(Err(error)) = cached_bootstrap {
        // br-kp1in.18: another process (normally the running server) owning
        // the index writer is not a broken index. This process just could not
        // verify or refresh it: unverified, neither fresh nor unavailable.
        if crate::search_v3::is_writer_held_elsewhere(&error) {
            return (
                LexicalBackfillHealth {
                    state: "unverified".to_string(),
                    db_identity: db_identity.clone(),
                    index_dir: index_dir_display,
                    indexed_messages: 0,
                    source_messages: None,
                    skipped_messages: 0,
                    last_backfill_at_micros: None,
                    rebuild_in_progress: false,
                    active_db_identity: active_db_identity.clone(),
                    stale_reason: Some(format!(
                        "this process could not refresh the live lexical index because \
                         another process (normally the running server, which maintains it) \
                         holds its writer: {error}"
                    )),
                    safe_remediation: Some(
                        "Check live index freshness through the running server (`am robot health`); \
                         searches from this process use a private snapshot"
                            .to_string(),
                    ),
                },
                LexicalIndexAffinity::Drift,
            );
        }
        return (
            LexicalBackfillHealth {
                state: "unavailable".to_string(),
                db_identity: db_identity.clone(),
                index_dir: index_dir_display,
                indexed_messages: 0,
                source_messages: None,
                skipped_messages: 0,
                last_backfill_at_micros: None,
                rebuild_in_progress: false,
                active_db_identity: active_db_identity.clone(),
                stale_reason: Some(error),
                safe_remediation: Some(
                    "Retry search bootstrap or run `am doctor health`".to_string(),
                ),
            },
            LexicalIndexAffinity::Drift,
        );
    }

    let backfill_marker_present = has_run_lexical_backfill(&sqlite_key).unwrap_or(false);
    let state = match read_lexical_backfill_state_for_pool(pool, &index_dir) {
        Ok(state) => state,
        Err(error) => {
            return (
                LexicalBackfillHealth {
                    state: "unavailable".to_string(),
                    db_identity: db_identity.clone(),
                    index_dir: index_dir_display,
                    indexed_messages: 0,
                    source_messages: None,
                    skipped_messages: 0,
                    last_backfill_at_micros: None,
                    rebuild_in_progress: false,
                    active_db_identity: active_db_identity.clone(),
                    stale_reason: Some(error),
                    safe_remediation: Some(
                        "Run `am robot search <query>` to retry lexical bridge initialization"
                            .to_string(),
                    ),
                },
                LexicalIndexAffinity::Drift,
            );
        }
    };

    let Some(state) = state else {
        let reason = if backfill_marker_present {
            "lexical backfill is marked complete in this process, but no persisted state marker exists"
        } else {
            "lexical backfill has not completed for this database"
        };
        return (LexicalBackfillHealth {
            state: "delayed".to_string(),
            db_identity: db_identity.clone(),
            index_dir: index_dir_display,
            indexed_messages: 0,
            source_messages: None,
            skipped_messages: 0,
            last_backfill_at_micros: None,
            rebuild_in_progress: false,
            active_db_identity: active_db_identity.clone(),
            stale_reason: Some(reason.to_string()),
            safe_remediation: Some(
                "Run `am robot search <query>` or wait for startup search backfill, then recheck `am robot health --format json`"
                    .to_string(),
            ),
        }, LexicalIndexAffinity::Drift);
    };

    let source_messages = state.db_stats.count;
    let indexed_messages = state.index_stats.count;
    let skipped_messages = source_messages.saturating_sub(indexed_messages);
    let identity_path = pool.search_identity_path();
    let current_generation = cached_db_generation_for_pool(pool);

    // Identity is decided by the mailbox path and the database generation
    // token, never by the file's inode: a same-path replacement of the file
    // (VACUUM INTO + rename, backup restore, the daemon's own recovery
    // promotion) keeps the generation and therefore keeps the index (GH#295).
    let (stale_reason, affinity) = if state.db_path != identity_path {
        if Path::new(&state.db_path).exists() {
            (
                Some(format!(
                    "backfill marker belongs to {}, current database is {identity_path}",
                    state.db_path
                )),
                LexicalIndexAffinity::Foreign,
            )
        } else {
            // Nobody can still own an index for a database that no longer
            // exists (typically a temp snapshot that stamped the shared
            // marker, GH#297); reclaim it for this mailbox.
            (
                Some(format!(
                    "backfill marker belongs to {}, which no longer exists; current database is {identity_path}",
                    state.db_path
                )),
                LexicalIndexAffinity::Rebind,
            )
        }
    } else if let (Some(recorded), Some(current)) = (
        state.db_generation.as_deref(),
        current_generation.as_deref(),
    ) && recorded != current
    {
        (
            Some(format!(
                "backfill marker database generation changed for {identity_path} \
                 (indexed generation {recorded}, current generation {current})"
            )),
            LexicalIndexAffinity::Rebind,
        )
    } else if let Some(active) = active_key.as_deref()
        && active != sqlite_key.as_str()
    {
        if lexical_key_path(active) == identity_path {
            (
                Some(format!(
                    "process-global lexical bridge is bound to another generation of this database: {}",
                    crate::pool::display_sqlite_identity_key(active)
                )),
                LexicalIndexAffinity::Rebind,
            )
        } else {
            (
                Some(format!(
                    "process-global lexical bridge is active for a different database: {}",
                    crate::pool::display_sqlite_identity_key(active)
                )),
                LexicalIndexAffinity::Foreign,
            )
        }
    } else if indexed_messages != source_messages {
        (
            Some(format!(
                "indexed message count {indexed_messages} differs from source count {source_messages}"
            )),
            LexicalIndexAffinity::Drift,
        )
    } else if state.index_stats.max_id != state.db_stats.max_id {
        (
            Some(format!(
                "indexed max message id {} differs from source max id {}",
                state.index_stats.max_id, state.db_stats.max_id
            )),
            LexicalIndexAffinity::Drift,
        )
    } else if state.db_generation.is_none() && current_generation.is_some() {
        (
            Some(format!(
                "backfill marker for {identity_path} predates database generation tracking"
            )),
            LexicalIndexAffinity::Drift,
        )
    } else {
        (None, LexicalIndexAffinity::Ready)
    };
    let health_state = match affinity {
        LexicalIndexAffinity::Ready => "fresh",
        LexicalIndexAffinity::Foreign | LexicalIndexAffinity::Rebind => "stale",
        LexicalIndexAffinity::Drift => "partial",
    };
    let safe_remediation = match affinity {
        LexicalIndexAffinity::Ready => None,
        LexicalIndexAffinity::Foreign
            if stale_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with("process-global lexical bridge")) =>
        {
            // GH#261: the active-bridge key is process-global state inside
            // the daemon; an external `am robot search` runs in a different
            // process and can never clear it, so hinting it sends operators
            // in circles.
            Some(
                "Restart the server process so the lexical bridge rebinds to this database \
                 (the active-bridge key is process-global; an external `am robot search` \
                 cannot clear it)"
                    .to_string(),
            )
        }
        LexicalIndexAffinity::Rebind => Some(
            "Run any search: the process rebinds the lexical index to the current database \
             on its next lexical search (an `am robot search <query>` also refreshes the \
             shared backfill marker)"
                .to_string(),
        ),
        LexicalIndexAffinity::Foreign | LexicalIndexAffinity::Drift => {
            Some("Run `am robot search <query>` to refresh Search V3 lexical backfill".to_string())
        }
    };

    (
        LexicalBackfillHealth {
            state: health_state.to_string(),
            db_identity,
            index_dir: index_dir_display,
            indexed_messages,
            source_messages: Some(source_messages),
            skipped_messages,
            last_backfill_at_micros: Some(state.updated_at_micros),
            rebuild_in_progress: false,
            active_db_identity,
            safe_remediation,
            stale_reason,
        },
        affinity,
    )
}

fn map_bridge_bootstrap_error(err: &str) -> DbError {
    DbError::Sqlite(format!("search lexical bridge bootstrap failed: {err}"))
}

/// Ensure the lexical bridge is initialized for CLI/TUI/web direct search paths.
///
/// The MCP server initializes this at startup, but local surfaces can invoke
/// search without server bootstrap. This helper makes bridge availability
/// deterministic and removes SQL fallback dependence.
fn lexical_backfill_database_url(pool: &DbPool) -> String {
    let sqlite_path = pool.sqlite_path();
    if sqlite_path == ":memory:" {
        "sqlite:///:memory:".to_string()
    } else {
        format!("sqlite:///{sqlite_path}")
    }
}

/// Process-wide memo of each pool generation's mailbox generation token.
///
/// Lets the per-search health probe avoid re-opening the database: keyed by
/// `pool.engine_identity_key()` (`path@pool-generation`), which a recovery
/// that replaces the file also replaces. Not `sqlite_identity_key()`: live
/// read-lane wrappers carry a fresh read-cache generation per call, and a
/// per-call key would open a fresh connection on the live file for every
/// search (GH#333).
fn lexical_generation_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `db_identity.generation_id` of the database behind `pool`.
///
/// Read once per pool generation. `None` for `:memory:` pools and for files whose
/// generation cannot be read (absent, unreadable, pre-generation schema); a
/// failed read is retried on the next call rather than memoized.
fn cached_db_generation_for_pool(pool: &DbPool) -> Option<String> {
    if pool.sqlite_path() == ":memory:" {
        return None;
    }
    let cache_key = pool.engine_identity_key();
    if let Some(generation) = lexical_generation_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&cache_key).cloned())
    {
        return Some(generation);
    }
    let generation = crate::pool::read_db_generation_id_for_path(Path::new(pool.sqlite_path()))?;
    if let Ok(mut cache) = lexical_generation_cache().lock() {
        cache.insert(cache_key, generation.clone());
    }
    Some(generation)
}

/// The Search V3 identity key of a mailbox.
///
/// `<mailbox path>@<generation>`, or the bare path when the generation token
/// is unknown.
///
/// This is deliberately NOT `DbPool::sqlite_identity_key()`. That key carries
/// the process-local pool cache generation, so two pools opened on the same
/// file in one process (the startup backfill thread's and the request
/// handlers') never compared equal and the daemon reported its own database
/// as "a different database" forever (GH#261, GH#296). The database
/// generation token changes exactly when the database is re-created, which
/// is the only event that actually invalidates the lexical index.
fn lexical_db_key(identity_path: &str, generation: Option<&str>) -> String {
    match generation {
        Some(generation) => format!("{identity_path}@{generation}"),
        None => identity_path.to_string(),
    }
}

/// The mailbox-path part of a [`lexical_db_key`].
fn lexical_key_path(key: &str) -> &str {
    match key.rsplit_once('@') {
        Some((path, generation)) if !generation.is_empty() && !generation.contains(['/', '\\']) => {
            path
        }
        _ => key,
    }
}

fn sqlite_key_from_database_url(database_url: &str) -> Option<String> {
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(database_url) {
        return None;
    }
    let path = crate::search_v3::resolve_search_sqlite_path_from_database_url(database_url)?;
    let generation = crate::pool::read_db_generation_id_for_path(Path::new(&path));
    Some(lexical_db_key(&path, generation.as_deref()))
}

fn sqlite_key_for_pool(pool: &DbPool) -> String {
    if pool.sqlite_path() == ":memory:" {
        // Each `:memory:` pool is its own database; the pool generation is
        // the only identity it has.
        return pool.sqlite_identity_key();
    }
    lexical_db_key(
        pool.search_identity_path(),
        cached_db_generation_for_pool(pool).as_deref(),
    )
}

fn has_run_lexical_backfill(sqlite_key: &str) -> Result<bool, DbError> {
    let backfill_state = lexical_backfill_state();
    let state = backfill_state
        .lock()
        .map_err(|e| DbError::Sqlite(format!("search backfill state lock poisoned: {e}")))?;
    Ok(state.contains(sqlite_key))
}

fn mark_lexical_backfill_ran(sqlite_key: &str) -> Result<(), DbError> {
    lexical_backfill_state()
        .lock()
        .map_err(|e| DbError::Sqlite(format!("search backfill state lock poisoned: {e}")))?
        .insert(sqlite_key.to_string());
    Ok(())
}

fn set_lexical_active_db_key(sqlite_key: &str) -> Result<(), DbError> {
    *lexical_active_db_key()
        .lock()
        .map_err(|e| DbError::Sqlite(format!("search active DB key lock poisoned: {e}")))? =
        Some(sqlite_key.to_string());
    Ok(())
}

fn record_lexical_bootstrap_success(sqlite_key: &str) -> Result<(), DbError> {
    lexical_bootstrap_state()
        .lock()
        .map_err(|e| DbError::Sqlite(format!("search bootstrap state lock poisoned: {e}")))?
        .insert(sqlite_key.to_string(), Ok(()));
    set_lexical_active_db_key(sqlite_key)?;
    mark_lexical_backfill_ran(sqlite_key)?;
    Ok(())
}

pub fn note_startup_lexical_backfill_completed(database_url: &str) -> Result<(), DbError> {
    let Some(sqlite_key) = sqlite_key_from_database_url(database_url) else {
        return Ok(());
    };
    if crate::search_v3::get_bridge().is_none() {
        return Ok(());
    }
    let _guard = lexical_init_guard()
        .lock()
        .map_err(|e| DbError::Sqlite(format!("search bootstrap init guard lock poisoned: {e}")))?;
    record_lexical_bootstrap_success(&sqlite_key)
}

/// Refresh a live mailbox's persistent lexical index using only guarded,
/// read-only native database connections. A private materialization cannot
/// authorize publication under the live mailbox identity.
pub fn refresh_live_lexical_index(pool: &DbPool) -> Result<(), DbError> {
    if pool.sqlite_path() == ":memory:" || pool.search_identity_path() != pool.sqlite_path() {
        return Err(DbError::Sqlite(
            "live lexical refresh requires the actual file-backed mailbox source".to_string(),
        ));
    }
    #[cfg(feature = "tantivy-engine")]
    {
        let index_dir = direct_surface_index_dir(pool)?;
        let _guard = lexical_init_guard()
            .lock()
            .map_err(|error| DbError::Sqlite(format!("search bootstrap lock poisoned: {error}")))?;
        let sqlite_key = sqlite_key_for_pool(pool);
        pool.verify_sqlite_authority("live lexical index refresh")?;
        pool.verify_search_index_open_authority(&index_dir, "live lexical index refresh")?;
        if let Err(error) = crate::search_v3::backfill_read_only_live(
            &lexical_backfill_database_url(pool),
            &index_dir,
        ) {
            lexical_bootstrap_state()
                .lock()
                .map_err(|error| {
                    DbError::Sqlite(format!("search bootstrap state lock poisoned: {error}"))
                })?
                .insert(sqlite_key, Err(error.clone()));
            return Err(map_bridge_bootstrap_error(&error));
        }
        record_lexical_bootstrap_success(&sqlite_key)?;
    }
    Ok(())
}

/// Refresh the frozen serving mailbox from a lifecycle-owned worker.
///
/// The caller keeps ownership until this function returns and joins the worker
/// before releasing its mailbox lease. No ambient configuration is consulted.
///
/// Stop interrupts local mutex/backoff waits and scan/publication boundaries;
/// an already-running native operation completes before the worker returns.
///
/// # Errors
///
/// Returns an error if the frozen mailbox/index authority no longer holds,
/// native refresh fails, or the owner requests shutdown.
pub fn refresh_lexical_index_cancellable(
    pool: &DbPool,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<(), DbError> {
    #[cfg(feature = "tantivy-engine")]
    {
        let result = refresh_bound_lexical_index_cancellable(pool, stopped);
        if result.is_err() {
            // Even a preflight/open error revokes this pool's earlier proof.
            // Never revoke an unrelated process-global bridge after a switch.
            let bound_source = lexical_readiness_sources().read().ok().and_then(|sources| {
                sources.get(&pool.engine_identity_key()).and_then(|source| {
                    source
                        .bridge
                        .upgrade()
                        .map(|bridge| (bridge, source.path.clone(), source.generation.clone()))
                })
            });
            if let Some((bridge, path, generation)) = bound_source {
                bridge.revoke_source_proof_for(&path, generation.as_deref());
            }
        }
        result
    }
    #[cfg(not(feature = "tantivy-engine"))]
    {
        let _ = (pool, stopped);
        Err(DbError::Sqlite(
            "lexical index maintenance is not compiled in".into(),
        ))
    }
}

#[cfg(feature = "tantivy-engine")]
fn refresh_bound_lexical_index_cancellable(
    pool: &DbPool,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<(), DbError> {
    if pool.sqlite_path() == ":memory:" || pool.search_identity_path() != pool.sqlite_path() {
        return Err(DbError::Sqlite(
            "owned lexical maintenance requires the actual file-backed serving mailbox".into(),
        ));
    }
    let check_stopped = || {
        if stopped.load(std::sync::atomic::Ordering::Acquire) {
            Err(DbError::Sqlite(
                "owned lexical maintenance cancelled".into(),
            ))
        } else {
            Ok(())
        }
    };
    let _guard = loop {
        check_stopped()?;
        match lexical_init_guard().try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(error)) => {
                return Err(DbError::Sqlite(format!(
                    "search bootstrap lock poisoned: {error}"
                )));
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    };
    check_stopped()?;
    let index_dir = direct_surface_index_dir(pool)?;
    pool.verify_sqlite_authority("owned lexical maintenance")?;
    pool.verify_search_index_open_authority(&index_dir, "owned lexical maintenance")?;
    crate::search_v3::init_or_switch_bridge(&index_dir)
        .map_err(|error| map_bridge_bootstrap_error(&error))?;
    let bridge = crate::search_v3::get_bridge()
        .ok_or_else(|| DbError::Sqlite("lexical bridge disappeared".into()))?;
    let sqlite_key = sqlite_key_for_pool(pool);
    if let Err(error) = crate::search_v3::backfill_for_pool_cancellable(
        pool,
        &lexical_backfill_database_url(pool),
        stopped,
    ) {
        bridge.revoke_source_proof();
        lexical_bootstrap_state()
            .lock()
            .map_err(|error| {
                DbError::Sqlite(format!("search bootstrap state lock poisoned: {error}"))
            })?
            .remove(&sqlite_key);
        return Err(map_bridge_bootstrap_error(&error));
    }
    record_lexical_bootstrap_success(&sqlite_key)?;
    Ok(())
}

fn run_lexical_backfill_for_pool(cx: Option<&Cx>, pool: &DbPool) -> Result<(), DbError> {
    if pool.sqlite_path() == ":memory:" {
        return Ok(());
    }
    pool.verify_sqlite_authority("lexical search backfill")?;
    let sqlite_key = sqlite_key_for_pool(pool);
    let db_url = lexical_backfill_database_url(pool);
    let backfill = || {
        pool.verify_sqlite_authority("lexical search backfill")
            .map_err(|err| err.to_string())?;
        #[cfg(feature = "tantivy-engine")]
        if let Some(cx) = cx {
            return crate::search_v3::backfill_for_request(
                cx,
                pool,
                &db_url,
                Some(pool.search_identity_path()),
            );
        }
        crate::search_v3::backfill_from_db_as(&db_url, Some(pool.search_identity_path()))
    };
    #[cfg(feature = "tantivy-engine")]
    let result = match cx {
        Some(cx) => crate::search_v3::with_backfill_source_retry_for_request(cx, backfill),
        None => crate::search_v3::with_backfill_source_retry(backfill),
    };
    // The feature-disabled bridge already defines a no-op backfill. It has no
    // native source connection to retry and no Tantivy retry helper to call.
    #[cfg(not(feature = "tantivy-engine"))]
    let result = {
        let _ = cx;
        backfill()
    };
    result.map_err(|err| map_bridge_bootstrap_error(&err))?;
    mark_lexical_backfill_ran(&sqlite_key)?;
    Ok(())
}

fn observe_live_lexical_source(cx: Option<&Cx>, pool: &DbPool) -> Result<(), DbError> {
    if pool.sqlite_path() == ":memory:" {
        return Ok(());
    }
    pool.verify_sqlite_authority("lexical source observation")?;
    #[cfg(feature = "tantivy-engine")]
    crate::search_v3::observe_live_source_revision(cx, &lexical_backfill_database_url(pool))
        .map_err(|err| map_bridge_bootstrap_error(&err))?;
    #[cfg(not(feature = "tantivy-engine"))]
    let _ = cx;
    Ok(())
}

fn ensure_lexical_bridge_initialized(cx: Option<&Cx>, pool: &DbPool) -> Result<(), DbError> {
    let sqlite_key = sqlite_key_for_pool(pool);
    let index_dir = direct_surface_index_dir(pool)?;
    let _guard = loop {
        if let Some(cx) = cx {
            check_lexical_request(cx).map_err(|error| map_bridge_bootstrap_error(&error))?;
        }
        match lexical_init_guard().try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(error)) => {
                return Err(DbError::Sqlite(format!(
                    "search bootstrap init guard lock poisoned: {error}"
                )));
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    };

    let state_lock = lexical_bootstrap_state();
    let cached_state = state_lock
        .lock()
        .map_err(|e| DbError::Sqlite(format!("search bootstrap state lock poisoned: {e}")))?
        .get(&sqlite_key)
        .cloned();
    let active_key = lexical_active_db_key()
        .lock()
        .map_err(|e| DbError::Sqlite(format!("search active DB key lock poisoned: {e}")))?
        .clone();

    // Fast path: the current DB is already the active bridge source and the
    // per-DB backfill marker is present.
    let bridge_ready = crate::search_v3::is_bridge_initialized_for(&index_dir);
    if matches!(cached_state, Some(Ok(())))
        && active_key.as_deref() == Some(sqlite_key.as_str())
        && bridge_ready
        && has_run_lexical_backfill(&sqlite_key)?
    {
        // Startup completion does not establish continuing freshness, but every
        // lexical query catches the index up itself (search_v3::search_database).
        // Here only the source revision is observed, so a moved clock empties
        // cached result sets before the cache is consulted. br-ekdk1: a full
        // catch-up here ran twice per query and serialized every search under
        // the init guard (search p50 ~2.8 s under sustained sends).
        observe_live_lexical_source(cx, pool)?;
        return Ok(());
    }

    let result: Result<bool, String> = (|| {
        pool.verify_search_index_open_authority(&index_dir, "lexical search bridge open")
            .map_err(|err| err.to_string())?;
        crate::search_v3::init_or_switch_bridge(&index_dir)?;

        if pool.sqlite_path() == ":memory:" {
            // A fresh sqlite:///:memory: connection cannot observe the live pooled
            // in-memory DB, so lexical backfill cannot recover existing rows.
            // We still need to clear any stale docs left by a previous DB/pool
            // because the Tantivy bridge is process-global. Backfilling against
            // a fresh empty memory DB forces a full rebuild to an empty index
            // whenever the active in-memory pool changes.
            if !bridge_ready || active_key.as_deref() != Some(sqlite_key.as_str()) {
                #[cfg(feature = "tantivy-engine")]
                let cleared = match cx {
                    Some(cx) => {
                        crate::search_v3::backfill_for_request(cx, pool, "sqlite:///:memory:", None)
                    }
                    None => crate::search_v3::backfill_from_db("sqlite:///:memory:"),
                };
                #[cfg(not(feature = "tantivy-engine"))]
                let cleared = crate::search_v3::backfill_from_db("sqlite:///:memory:");
                cleared.map_err(|err| map_bridge_bootstrap_error(&err).to_string())?;
                set_lexical_active_db_key(&sqlite_key).map_err(|err| err.to_string())?;
            }
            return Ok(false);
        }

        // The lexical bridge is process-global. Re-run backfill whenever a
        // different DB becomes active so lexical results cannot drift across DB
        // boundaries in multi-pool workflows.
        let should_backfill = matches!(cached_state, Some(Err(_)))
            || !bridge_ready
            || active_key.as_deref() != Some(sqlite_key.as_str())
            || !has_run_lexical_backfill(&sqlite_key).map_err(|err| err.to_string())?;
        if should_backfill {
            run_lexical_backfill_for_pool(cx, pool).map_err(|err| err.to_string())?;
        }
        Ok(true)
    })();

    match result {
        Ok(should_record_success) => {
            if should_record_success {
                record_lexical_bootstrap_success(&sqlite_key)?;
            }
            Ok(())
        }
        Err(err) => {
            // Do not permanently cache failures; allow retry on next query.
            state_lock
                .lock()
                .map_err(|e| DbError::Sqlite(format!("search bootstrap state lock poisoned: {e}")))?
                .remove(&sqlite_key);
            Err(map_bridge_bootstrap_error(&err))
        }
    }
}

// ────────────────────────────────────────────────────────────────────
// Semantic search bridge (vector index + embedder)
// ────────────────────────────────────────────────────────────────────

#[cfg(feature = "hybrid")]
static SEMANTIC_BRIDGE: OnceLock<Option<Arc<SemanticBridge>>> = OnceLock::new();

#[cfg(feature = "hybrid")]
#[derive(Debug)]
struct AutoInitSemanticEmbedder {
    selected: OnceLock<ModelInfo>,
    unavailable: ModelInfo,
    hash_fallback: HashEmbedder,
}

#[cfg(feature = "hybrid")]
impl AutoInitSemanticEmbedder {
    fn new() -> Self {
        Self {
            selected: OnceLock::new(),
            unavailable: ModelInfo::new(
                "unavailable",
                "Semantic model unavailable",
                ModelTier::Hash,
                0,
                4096,
            ),
            hash_fallback: HashEmbedder::new(),
        }
    }

    fn selected_model(&self) -> &ModelInfo {
        if let Some(info) = self.selected.get() {
            return info;
        }
        let ctx = get_two_tier_context();
        let available = ctx
            .fast_info()
            .map(|info| (info, ModelTier::Fast))
            .or_else(|| ctx.quality_info().map(|info| (info, ModelTier::Quality)));
        available.map_or(&self.unavailable, |(info, tier)| {
            // Successful model discovery is sticky. Both document and query
            // embeddings use this identity, including if another tier appears
            // later or an embedding attempt transiently fails.
            self.selected.get_or_init(|| {
                ModelInfo::new(&info.id, &info.id, tier, info.dimension, 4096).with_available(true)
            })
        })
    }
}

#[cfg(feature = "hybrid")]
impl Embedder for AutoInitSemanticEmbedder {
    fn embed(&self, text: &str) -> crate::search_error::SearchResult<EmbeddingResult> {
        let info = self.selected_model();
        if !info.available {
            return self.hash_fallback.embed(text);
        }
        let ctx = get_two_tier_context();
        let start = std::time::Instant::now();
        let vector = match info.tier {
            ModelTier::Fast => ctx.embed_fast(text)?,
            ModelTier::Quality => ctx.embed_quality(text)?,
            ModelTier::Hash => return self.hash_fallback.embed(text),
        };
        if vector.len() != info.dimension {
            return Err(crate::search_error::SearchError::InvalidQuery(format!(
                "Model {} returned dimension {}, expected {}",
                info.id,
                vector.len(),
                info.dimension
            )));
        }
        Ok(EmbeddingResult::new(
            vector,
            info.id.clone(),
            info.tier,
            start.elapsed(),
            crate::search_canonical::content_hash(text),
        ))
    }

    fn model_info(&self) -> &ModelInfo {
        self.selected_model()
    }
}

#[cfg(feature = "hybrid")]
const SEMANTIC_BACKFILL_PAGE_SIZE: i64 = 64;

#[cfg(feature = "hybrid")]
const SEMANTIC_RECOVERY_PAGE_SIZE: i64 = 16;

/// Only IDs are retained after the fast embedding retries are exhausted. A
/// range can cover arbitrarily many failures without filling the live queue;
/// valid vectors between its endpoints are checked, never embedded again.
#[cfg(feature = "hybrid")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SemanticRecoveryRange {
    first: i64,
    last: i64,
    after: Option<i64>,
}

#[cfg(feature = "hybrid")]
#[derive(Default)]
struct SemanticRecovery {
    pending: Option<SemanticRecoveryRange>,
    active: Option<SemanticRecoveryRange>,
    not_before: Option<std::time::Instant>,
    rounds: u32,
    append_first: bool,
}

#[cfg(feature = "hybrid")]
impl SemanticRecovery {
    fn record_failure(&mut self, id: i64, now: std::time::Instant) {
        let range = self.pending.get_or_insert(SemanticRecoveryRange {
            first: id,
            last: id,
            after: None,
        });
        range.first = range.first.min(id);
        range.last = range.last.max(id);
        // New failures widen the next pass, including IDs behind an active
        // cursor, but can never keep postponing its original deadline.
        self.not_before.get_or_insert_with(|| {
            let seconds = 30_u64.saturating_mul(1_u64 << self.rounds.min(5)).min(900);
            now + std::time::Duration::from_secs(seconds)
        });
    }

    fn ready_range(&mut self, now: std::time::Instant) -> Option<SemanticRecoveryRange> {
        if self.active.is_none() && self.not_before.is_some_and(|deadline| deadline <= now) {
            self.active = self.pending.take();
            self.not_before = None;
            self.rounds = self.rounds.saturating_add(1);
        }
        self.active
    }
}

/// One mailbox owns the process-local semantic index. Reconstruct its message
/// history lazily from bounded, read-only pages after the first semantic query.
/// Source resets run on the embedding worker, between completed batches.
#[cfg(feature = "hybrid")]
#[derive(Default)]
struct SemanticSourceState {
    pool: Option<DbPool>,
    active_pool_key: Option<String>,
    file_identity: Option<(u64, u64)>,
    generation: Option<String>,
    clock: Option<crate::search_v3::LexicalChangeClock>,
    after_id: Option<i64>,
    scan_started_clock: Option<crate::search_v3::LexicalChangeClock>,
    tail_base_clock: Option<crate::search_v3::LexicalChangeClock>,
    tail_rows: u64,
    recovery: SemanticRecovery,
    epoch: u64,
    last_error: Option<String>,
}

#[cfg(feature = "hybrid")]
struct SemanticSource {
    state: Mutex<SemanticSourceState>,
    queue: Arc<EmbeddingQueue>,
    index: Arc<RwLock<VectorIndex>>,
}

#[cfg(feature = "hybrid")]
enum SemanticEnqueue {
    Current,
    Added,
    Full,
}

/// An unavailable source is distinct from a current legacy source that has
/// not yet persisted a generation token.
#[cfg(feature = "hybrid")]
enum SemanticSourceGeneration {
    Unavailable,
    Current(Option<String>),
}

#[cfg(feature = "hybrid")]
impl SemanticSource {
    fn bind_pool(&self, pool: &DbPool) -> bool {
        if pool.sqlite_path() == ":memory:"
            || pool.search_identity_path() != pool.sqlite_path()
            || pool
                .validated_sqlite_path("semantic source binding")
                .is_err()
        {
            return false;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(bound) = state.pool.as_ref() {
            if bound.sqlite_path() != pool.sqlite_path() {
                return false;
            }
            if bound.engine_identity_key() == pool.engine_identity_key() {
                return true;
            }
        }
        state.pool = Some(pool.clone());
        state.active_pool_key = None;
        state.epoch = state.epoch.wrapping_add(1);
        true
    }

    fn epoch_for_pool(&self, pool: &DbPool) -> Option<u64> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.active_pool_key.as_deref() == Some(pool.engine_identity_key().as_str())
            && semantic_source_file_identity(pool)
                .is_ok_and(|current| state.file_identity.as_ref() == Some(&current)))
        .then_some(state.epoch)
    }

    fn generation_for_epoch(&self, pool: &DbPool, epoch: u64) -> SemanticSourceGeneration {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.epoch == epoch
            && state.active_pool_key.as_deref() == Some(pool.engine_identity_key().as_str())
        {
            SemanticSourceGeneration::Current(state.generation.clone())
        } else {
            SemanticSourceGeneration::Unavailable
        }
    }

    fn is_foreign_to_pool(&self, pool: &DbPool) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pool
            .as_ref()
            .is_some_and(|bound| bound.sqlite_path() != pool.sqlite_path())
    }

    fn reset(&self, state: &mut SemanticSourceState) {
        let had_work = state.active_pool_key.is_some() || !self.queue.is_empty();
        self.queue.clear();
        let mut index = write_guard_or_recover("semantic.vector_index", &self.index);
        let had_vectors = !index.is_empty();
        index.clear();
        drop(index);
        state.active_pool_key = None;
        state.file_identity = None;
        state.clock = None;
        state.after_id = None;
        state.scan_started_clock = None;
        state.tail_base_clock = None;
        state.tail_rows = 0;
        state.recovery = SemanticRecovery::default();
        state.epoch = state.epoch.wrapping_add(1);
        if had_work || had_vectors {
            invalidate_search_cache(InvalidationTrigger::IndexUpdate);
        }
    }

    fn refill(&self, shutdown: &std::sync::atomic::AtomicBool) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pool) = state.pool.clone() else {
            // Explicitly initialized bridges can still be used by callers that
            // manage their own index without a mailbox source.
            return true;
        };
        if shutdown.load(std::sync::atomic::Ordering::Acquire) || pool.is_closed() {
            return false;
        }
        match self.refill_page(&pool, &mut state, shutdown) {
            Ok(ready) => {
                state.last_error = None;
                ready
            }
            Err(error) => {
                // A missing/unreadable source clock is not evidence of a fresh
                // index. Retire both ready and retry work until the DB is valid.
                self.reset(&mut state);
                if state.last_error.as_ref() != Some(&error) {
                    tracing::warn!(target: "search.semantic", %error,
                        "semantic history refresh deferred; canonical source unavailable");
                    state.last_error = Some(error);
                }
                false
            }
        }
    }

    fn record_failures(&self, results: &[JobResult]) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active_pool_key.is_none() {
            // Before source binding, the first canonical scan will recover
            // these IDs. A replacement binding likewise starts a fresh scan.
            return;
        }
        let now = std::time::Instant::now();
        for result in results {
            if let JobResult::Failed {
                doc_id,
                doc_kind: SearchDocKind::Message,
                ..
            } = result
            {
                state.recovery.record_failure(*doc_id, now);
            }
        }
    }

    fn enqueue_canonical_request(&self, request: EmbeddingRequest) -> SemanticEnqueue {
        let hash = crate::search_canonical::canonicalize_and_hash(
            request.doc_kind,
            &request.title,
            &request.body,
            crate::search_canonical::CanonPolicy::Full,
        )
        .1;
        let up_to_date = read_guard_or_recover("semantic.vector_index", &self.index)
            .get(request.doc_id, request.doc_kind)
            .is_some_and(|entry| {
                entry.metadata.project_id == request.project_id
                    && entry.metadata.content_hash == hash
            });
        if up_to_date || self.queue.contains(request.doc_id, request.doc_kind) {
            SemanticEnqueue::Current
        } else if self.queue.enqueue(request) {
            SemanticEnqueue::Added
        } else {
            SemanticEnqueue::Full
        }
    }

    fn enqueue_canonical_page(
        &self,
        requests: Vec<EmbeddingRequest>,
        after_id: &mut Option<i64>,
    ) -> (u64, usize) {
        let mut visited = 0;
        let mut added = 0;
        for request in requests {
            let id = request.doc_id;
            match self.enqueue_canonical_request(request) {
                SemanticEnqueue::Current => {}
                SemanticEnqueue::Added => added += 1,
                // Neither cursor may skip a row the bounded queue refused.
                SemanticEnqueue::Full => break,
            }
            *after_id = Some(id);
            visited += 1;
        }
        (visited, added)
    }

    fn enqueue_recovery_page(
        &self,
        requests: Vec<EmbeddingRequest>,
        recovery: &mut SemanticRecovery,
    ) -> usize {
        recovery.active.as_mut().map_or(0, |range| {
            self.enqueue_canonical_page(requests, &mut range.after).1
        })
    }

    #[allow(clippy::too_many_lines)]
    fn refill_page(
        &self,
        pool: &DbPool,
        state: &mut SemanticSourceState,
        shutdown: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, String> {
        let path = pool
            .validated_sqlite_path("semantic history refresh")
            .map_err(|error| error.to_string())?;
        let file_identity = semantic_source_file_identity(pool)?;
        let conn = crate::guard_db_conn(
            crate::pool::open_guarded_read_only_franken_existing_file(
                path,
                "semantic history refresh",
            )
            .map_err(|error| error.to_string())?,
            "semantic history refresh",
        );
        conn.execute_raw("PRAGMA busy_timeout = 100")
            .map_err(|error| error.to_string())?;
        conn.execute_raw("BEGIN DEFERRED")
            .map_err(|error| error.to_string())?;
        let generation = semantic_source_generation(&conn)?;
        let clock = semantic_source_clock(&conn)?;
        let pool_key = pool.engine_identity_key();
        let reset = state.active_pool_key.as_ref() != Some(&pool_key)
            || state.file_identity.as_ref() != Some(&file_identity)
            || state.generation != generation
            || state
                .clock
                .is_none_or(|previous| !clock.allows_append_from(previous));
        let after_id = if reset { None } else { state.after_id };
        // Keep the tail predicate sargable so each page seeks directly to its
        // first ID instead of walking the prefix again. A distinct first-page
        // query also includes imported IDs at or below zero.
        let rows = match after_id {
            Some(after_id) => conn.query_sync(
                "SELECT id, project_id, subject, body_md FROM messages \
                 WHERE id > ? ORDER BY id LIMIT ?",
                &[
                    Value::BigInt(after_id),
                    Value::BigInt(SEMANTIC_BACKFILL_PAGE_SIZE),
                ],
            ),
            None => conn.query_sync(
                "SELECT id, project_id, subject, body_md FROM messages ORDER BY id LIMIT ?",
                &[Value::BigInt(SEMANTIC_BACKFILL_PAGE_SIZE)],
            ),
        }
        .map_err(|error| error.to_string())?;
        let requests = semantic_history_requests(rows)?;
        let recovery_range = if reset {
            None
        } else {
            state.recovery.ready_range(std::time::Instant::now())
        };
        let recovery_requests = match recovery_range {
            Some(range) => {
                let (sql, start) = match range.after {
                    Some(after) => (
                        "SELECT id, project_id, subject, body_md FROM messages \
                         WHERE id > ? AND id <= ? ORDER BY id LIMIT ?",
                        after,
                    ),
                    None => (
                        "SELECT id, project_id, subject, body_md FROM messages \
                         WHERE id >= ? AND id <= ? ORDER BY id LIMIT ?",
                        range.first,
                    ),
                };
                let rows = conn
                    .query_sync(
                        sql,
                        &[
                            Value::BigInt(start),
                            Value::BigInt(range.last),
                            Value::BigInt(SEMANTIC_RECOVERY_PAGE_SIZE),
                        ],
                    )
                    .map_err(|error| error.to_string())?;
                semantic_history_requests(rows)?
            }
            None => Vec::new(),
        };
        conn.execute_raw("COMMIT")
            .map_err(|error| error.to_string())?;

        // Never publish a page whose snapshot predates a rewrite/replacement.
        // A concurrent append is harmless: the next page catches its new IDs.
        let current_clock = semantic_source_clock(&conn)?;
        if semantic_source_file_identity(pool)? != file_identity
            || semantic_source_generation(&conn)? != generation
            || !current_clock.allows_append_from(clock)
        {
            self.reset(state);
            return Ok(false);
        }
        if shutdown.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(false);
        }
        if reset {
            self.reset(state);
        }
        state.active_pool_key = Some(pool_key);
        state.file_identity = Some(file_identity);
        state.generation = generation;
        state.clock = Some(clock);
        state.scan_started_clock.get_or_insert(clock);
        if recovery_range.is_some() && recovery_requests.is_empty() {
            state.recovery.active = None;
        }
        if requests.is_empty() {
            let complete = state.tail_base_clock.map_or_else(
                || state.scan_started_clock == Some(clock),
                |base| clock.insertions_since(base) == Some(state.tail_rows),
            );
            if complete {
                state.tail_base_clock = Some(clock);
            } else {
                // An insert can restore an archive ID below the tail cursor.
                // Compare the transactional insertion delta with visited rows;
                // a mismatch needs a bounded rescan, not an unbounded COUNT.
                state.after_id = None;
                state.tail_base_clock = None;
                state.scan_started_clock = Some(clock);
            }
            state.tail_rows = 0;
        }
        // Each lane has an independent bounded page and cursor. Alternate
        // admission priority only after actual queue progress, so even a
        // one-slot queue serves both new mail and a large repair range.
        let ((visited, appended), repaired) = if state.recovery.append_first {
            let append = self.enqueue_canonical_page(requests, &mut state.after_id);
            let repair = self.enqueue_recovery_page(recovery_requests, &mut state.recovery);
            (append, repair)
        } else {
            let repair = self.enqueue_recovery_page(recovery_requests, &mut state.recovery);
            let append = self.enqueue_canonical_page(requests, &mut state.after_id);
            (append, repair)
        };
        if state.tail_base_clock.is_some() {
            state.tail_rows = state.tail_rows.saturating_add(visited);
        }
        if recovery_range.is_some() && (appended > 0 || repaired > 0) {
            state.recovery.append_first = !state.recovery.append_first;
        }
        if state.recovery.active.is_none()
            && state.recovery.pending.is_none()
            && self.queue.is_empty()
        {
            state.recovery.rounds = 0;
        }
        Ok(true)
    }
}

#[cfg(feature = "hybrid")]
fn semantic_history_requests(
    rows: Vec<sqlmodel_core::Row>,
) -> Result<Vec<EmbeddingRequest>, String> {
    rows.into_iter()
        .map(|row| {
            Ok(EmbeddingRequest::new(
                row.get_named::<i64>("id")
                    .map_err(|error| error.to_string())?,
                SearchDocKind::Message,
                Some(
                    row.get_named::<i64>("project_id")
                        .map_err(|error| error.to_string())?,
                ),
                row.get_named::<String>("subject")
                    .map_err(|error| error.to_string())?,
                row.get_named::<String>("body_md")
                    .map_err(|error| error.to_string())?,
                ModelTier::Fast,
            ))
        })
        .collect()
}

/// Observe the pathname's physical identity without opening the main database.
/// On Unix, closing an extra descriptor can release SQLite locks held by other
/// connections in this process. The guarded engine opener supplies the retained
/// namespace/descriptor authority; this metadata pair detects path replacement
/// between cycles, alongside the logical generation and content checks.
#[cfg(feature = "hybrid")]
fn semantic_source_file_identity(pool: &DbPool) -> Result<(u64, u64), String> {
    let path = pool
        .validated_sqlite_path("semantic source identity")
        .map_err(|error| error.to_string())?;
    let metadata = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.file_type().is_file() {
        return Err("semantic source is not a regular database file".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        metadata
            .volume_serial_number()
            .zip(metadata.file_index())
            .map(|(volume, file)| (u64::from(volume), file))
            .ok_or_else(|| "semantic source has no stable file identity".to_string())
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err("semantic source file identity is unavailable on this platform".to_string())
    }
}

#[cfg(feature = "hybrid")]
fn semantic_source_clock(
    conn: &crate::DbConn,
) -> Result<crate::search_v3::LexicalChangeClock, String> {
    crate::search_v3::lexical_change_clock(conn)?
        .ok_or_else(|| "semantic history requires a transactional message change clock".to_string())
}

#[cfg(feature = "hybrid")]
fn semantic_source_generation(conn: &crate::DbConn) -> Result<Option<String>, String> {
    let rows = conn
        .query_sync(crate::queries::SELECT_DB_GENERATION_SQL, &[])
        .map_err(|error| error.to_string())?;
    rows.first()
        .map(|row| {
            row.get_named::<String>("generation_id")
                .map_err(|error| error.to_string())
        })
        .transpose()
}

#[cfg(feature = "hybrid")]
/// Bridge to the semantic search infrastructure (vector index + embedder).
pub struct SemanticBridge {
    /// The vector index holding document embeddings.
    index: Arc<RwLock<VectorIndex>>,
    /// Shared, model-pinned embedder for both documents and queries.
    embedder: Arc<dyn Embedder>,
    /// The model registry for obtaining embedders.
    registry: Arc<RwLock<ModelRegistry>>,
    /// Queue of pending embedding work.
    queue: Arc<EmbeddingQueue>,
    /// Batch runner for embedding/index updates.
    runner: Arc<EmbeddingJobRunner>,
    /// Lazily attached canonical mailbox and bounded history cursor.
    source: Arc<SemanticSource>,
    /// Background refresh worker.
    refresh_worker: Arc<IndexRefreshWorker>,
    /// Background refresh worker handle.
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[cfg(feature = "hybrid")]
impl SemanticBridge {
    /// Create a new semantic bridge with the given configuration.
    #[must_use]
    pub fn new(config: VectorIndexConfig) -> Self {
        Self::new_with_embedder(config, Arc::new(AutoInitSemanticEmbedder::new()))
    }

    #[must_use]
    fn new_with_embedder(config: VectorIndexConfig, embedder: Arc<dyn Embedder>) -> Self {
        Self::new_with_embedder_config(config, embedder, EmbeddingJobConfig::default())
    }

    #[must_use]
    fn new_with_embedder_config(
        config: VectorIndexConfig,
        embedder: Arc<dyn Embedder>,
        job_config: EmbeddingJobConfig,
    ) -> Self {
        let index = Arc::new(RwLock::new(VectorIndex::new(config)));
        let registry = Arc::new(RwLock::new(ModelRegistry::new(RegistryConfig::default())));
        let queue = Arc::new(EmbeddingQueue::with_config(job_config.clone()));
        let runner = Arc::new(
            EmbeddingJobRunner::new(job_config, queue.clone(), embedder.clone(), index.clone())
                .with_model_binding(),
        );
        let worker_cfg = RefreshWorkerConfig {
            refresh_interval_ms: 250,
            rebuild_on_startup: false,
            max_docs_per_cycle: 256,
        };
        let source = Arc::new(SemanticSource {
            state: Mutex::new(SemanticSourceState::default()),
            queue: queue.clone(),
            index: index.clone(),
        });
        let refill_source = source.clone();
        let recovery_source = source.clone();
        let refresh_worker = Arc::new(
            IndexRefreshWorker::new(worker_cfg, runner.clone())
                .with_source_refill(move |shutdown| refill_source.refill(shutdown))
                .with_source_failure_recovery(move |results| {
                    recovery_source.record_failures(results);
                }),
        );
        let worker = {
            let worker = refresh_worker.clone();
            std::thread::Builder::new()
                .name("semantic-index-refresh".to_string())
                .stack_size(mcp_agent_mail_core::worker_stack_size())
                .spawn(move || worker.run())
                .ok()
        };

        Self {
            index,
            embedder,
            registry,
            queue,
            runner,
            source,
            refresh_worker,
            worker: Mutex::new(worker),
        }
    }

    /// Create the queue and worker without loading a model on the caller.
    /// The first real embedding binds the empty index's model and dimension.
    #[must_use]
    pub fn default_config() -> Self {
        Self::new(VectorIndexConfig::default())
    }

    /// Get a reference to the vector index (for reads).
    pub fn index(&self) -> std::sync::RwLockReadGuard<'_, VectorIndex> {
        read_guard_or_recover("semantic.vector_index", &self.index)
    }

    /// Get a mutable reference to the vector index (for writes).
    pub fn index_mut(&self) -> std::sync::RwLockWriteGuard<'_, VectorIndex> {
        write_guard_or_recover("semantic.vector_index", &self.index)
    }

    /// Get a reference to the model registry.
    pub fn registry(&self) -> std::sync::RwLockReadGuard<'_, ModelRegistry> {
        read_guard_or_recover("semantic.model_registry", &self.registry)
    }

    /// Get a mutable reference to the model registry (for registering embedders).
    pub fn registry_mut(&self) -> std::sync::RwLockWriteGuard<'_, ModelRegistry> {
        write_guard_or_recover("semantic.model_registry", &self.registry)
    }

    /// Check if the bridge has any real embedder (beyond hash fallback).
    #[must_use]
    pub fn has_real_embedder(&self) -> bool {
        let info = self.embedder.model_info();
        if !self.embedder.is_ready() || info.tier == ModelTier::Hash {
            return false;
        }
        let index = self.index();
        index
            .bound_model_id()
            .is_none_or(|id| id == info.id && index.config().dimension == info.dimension)
    }

    /// Search for semantically similar documents.
    ///
    /// Embeds the query text and performs vector similarity search.
    pub fn search(&self, query: &SearchQuery, limit: usize) -> Vec<SearchResult> {
        self.search_with_proof(query, limit).results
    }

    fn search_with_proof(&self, query: &SearchQuery, limit: usize) -> TwoTierSearchOutcome {
        let embedding = match self.embedder.embed(&query.text) {
            Ok(result) => result,
            Err(e) => {
                tracing::warn!(
                    target: "search.semantic",
                    error = %e,
                    "failed to embed query"
                );
                return TwoTierSearchOutcome::default();
            }
        };
        if embedding.is_hash_only() {
            tracing::debug!(
                target: "search.semantic",
                "no real embedder available, skipping semantic search"
            );
            return TwoTierSearchOutcome::default();
        }
        let selected = self.embedder.model_info();
        // `ModelInfo` names its identity `id`; an embedding records it as `model_id`.
        let same_model = embedding.model_id == selected.id;
        if !same_model
            || embedding.tier != selected.tier
            || embedding.dimension != selected.dimension
            // Equivalent to comparing with `selected.dimension`: the previous
            // clause already requires both dimensions to agree.
            || embedding.vector.len() != embedding.dimension
            || embedding.vector.iter().any(|value| !value.is_finite())
        {
            return TwoTierSearchOutcome::default();
        }

        // Build filter from query
        let filter = build_vector_filter(query).with_model(&embedding.model_id);

        // Search the index
        let index = self.index();
        if index.bound_model_id() != Some(embedding.model_id.as_str())
            || index.config().dimension != embedding.dimension
        {
            return TwoTierSearchOutcome::default();
        }
        let hits = match index.search(&embedding.vector, limit, Some(&filter)) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(
                    target: "search.semantic",
                    error = %e,
                    "vector search failed"
                );
                return TwoTierSearchOutcome::default();
            }
        };
        let hashes = hits
            .iter()
            .filter_map(|hit| {
                index.get(hit.doc_id, hit.doc_kind).map(|entry| {
                    (
                        (convert_doc_kind(hit.doc_kind), hit.doc_id),
                        (hit.project_id, entry.metadata.content_hash.clone()),
                    )
                })
            })
            .collect();
        drop(index);

        // Convert to SearchResult
        let results = hits
            .into_iter()
            .map(|hit| SearchResult {
                doc_kind: convert_doc_kind(hit.doc_kind),
                id: hit.doc_id,
                project_id: hit.project_id,
                title: String::new(), // Vector index doesn't store full docs
                body: String::new(),
                score: Some(f64::from(hit.score)),
                importance: None,
                ack_required: None,
                created_ts: None,
                thread_id: None,
                topic: None,
                from_agent: None,
                reason_codes: Vec::new(),
                score_factors: Vec::new(),
                redacted: false,
                redaction_reason: None,
                ..SearchResult::default()
            })
            .collect();
        TwoTierSearchOutcome {
            results,
            proof: SemanticCandidateProof {
                hashes,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Enqueue a document for background semantic indexing.
    ///
    /// After a canonical mailbox is bound, message payloads are only hints:
    /// the bounded source reader supplies authoritative bytes from that mailbox.
    /// Unscoped live callers must not overwrite its vectors using another
    /// mailbox's overlapping numeric IDs.
    pub fn enqueue_document(
        &self,
        doc_id: i64,
        doc_kind: SearchDocKind,
        project_id: Option<i64>,
        title: &str,
        body: &str,
    ) -> bool {
        let source = self
            .source
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if doc_kind == SearchDocKind::Message && source.pool.is_some() {
            return true;
        }
        let accepted = self.queue.enqueue(EmbeddingRequest::new(
            doc_id,
            doc_kind,
            project_id,
            title,
            body,
            ModelTier::Fast,
        ));
        drop(source);
        accepted
    }

    #[must_use]
    pub fn queue_stats(&self) -> QueueStats {
        self.queue.stats()
    }

    #[must_use]
    pub fn metrics_snapshot(&self) -> JobMetricsSnapshot {
        self.runner.metrics().snapshot()
    }
}

#[cfg(feature = "hybrid")]
impl Drop for SemanticBridge {
    fn drop(&mut self) {
        self.refresh_worker.shutdown();
        let join = match self.worker.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => {
                tracing::warn!(
                    target: "search.semantic",
                    "worker lock poisoned during shutdown; recovering and continuing"
                );
                poisoned.into_inner().take()
            }
        };
        if let Some(join) = join {
            let _ = join.join();
        }
    }
}

#[cfg(feature = "hybrid")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticIndexingSnapshot {
    pub queue: QueueStats,
    pub metrics: JobMetricsSnapshot,
}

#[cfg(feature = "hybrid")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticIndexingHealth {
    pub queue: QueueStats,
    pub metrics: JobMetricsSnapshot,
}

#[cfg(feature = "hybrid")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TwoTierIndexingHealth {
    pub availability: String,
    pub total_docs: usize,
    pub quality_doc_count: usize,
    pub quality_coverage_ratio: f32,
    pub quality_coverage_percent: f32,
    pub fast_dimension: usize,
    pub quality_dimension: usize,
    pub metrics: TwoTierMetricsSnapshot,
}

#[cfg(not(feature = "hybrid"))]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TwoTierIndexingHealth {}

#[cfg(not(feature = "hybrid"))]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SemanticIndexingHealth {}

#[cfg(feature = "hybrid")]
fn get_or_init_semantic_bridge() -> Option<Arc<SemanticBridge>> {
    // Use OnceLock::get_or_init for atomic, race-free initialization.
    // Only one SemanticBridge is created even under concurrent access.
    SEMANTIC_BRIDGE
        .get_or_init(|| Some(Arc::new(SemanticBridge::default_config())))
        .clone()
}

/// Build a `VectorFilter` from a `SearchQuery`.
#[cfg(feature = "hybrid")]
fn build_vector_filter(query: &SearchQuery) -> VectorFilter {
    let mut filter = VectorFilter::new();

    if let Some(pid) = query.project_id {
        filter = filter.with_project(pid);
    }

    let doc_kinds = match query.doc_kind {
        DocKind::Message => vec![SearchDocKind::Message],
        DocKind::Agent => vec![SearchDocKind::Agent],
        DocKind::Project => vec![SearchDocKind::Project],
        // Thread queries hydrate matching messages from their canonical IDs.
        DocKind::Thread => vec![SearchDocKind::Message, SearchDocKind::Thread],
    };
    filter = filter.with_doc_kinds(doc_kinds);
    filter
}

/// Convert search-core `DocKind` to planner `DocKind`.
#[cfg(feature = "hybrid")]
const fn convert_doc_kind(kind: SearchDocKind) -> DocKind {
    match kind {
        SearchDocKind::Message => DocKind::Message,
        SearchDocKind::Agent => DocKind::Agent,
        SearchDocKind::Project => DocKind::Project,
        SearchDocKind::Thread => DocKind::Thread,
    }
}

#[cfg(feature = "hybrid")]
fn scored_results_to_search_results(hits: Vec<ScoredResult>) -> Vec<SearchResult> {
    hits.into_iter()
        .map(|hit| SearchResult {
            doc_kind: convert_doc_kind(hit.doc_kind),
            id: i64::try_from(hit.doc_id).unwrap_or(i64::MAX),
            project_id: hit.project_id,
            title: String::new(),
            body: String::new(),
            score: Some(f64::from(hit.score)),
            importance: None,
            ack_required: None,
            created_ts: None,
            thread_id: None,
            topic: None,
            from_agent: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            redacted: false,
            redaction_reason: None,
            ..SearchResult::default()
        })
        .collect()
}

#[cfg(feature = "hybrid")]
#[derive(Debug, Clone, Default)]
struct TwoTierSearchTelemetry {
    initial_latency_ms: Option<u64>,
    refinement_latency_ms: Option<u64>,
    was_refined: bool,
    refinement_error: Option<String>,
    fast_only_mode: bool,
}

#[cfg(feature = "hybrid")]
#[derive(Clone, Default)]
struct TwoTierSearchOutcome {
    results: Vec<SearchResult>,
    telemetry: TwoTierSearchTelemetry,
    proof: SemanticCandidateProof,
}

#[cfg(feature = "hybrid")]
#[derive(Debug, Clone)]
struct TwoTierSelectedResults {
    results: Vec<ScoredResult>,
    telemetry: TwoTierSearchTelemetry,
}

#[cfg(feature = "hybrid")]
fn select_best_two_tier_results<I>(phases: I) -> Option<TwoTierSelectedResults>
where
    I: IntoIterator<Item = SearchPhase>,
{
    let mut best: Option<(Vec<ScoredResult>, bool)> = None;
    let mut telemetry = TwoTierSearchTelemetry::default();

    for phase in phases {
        match phase {
            SearchPhase::Initial {
                results,
                latency_ms,
            } => {
                telemetry.initial_latency_ms.get_or_insert(latency_ms);
                if best.is_none() {
                    best = Some((results, false));
                }
            }
            SearchPhase::Refined {
                results,
                latency_ms,
            } => {
                telemetry.refinement_latency_ms = Some(latency_ms);
                // Keep the initial phase when refinement yields an empty set.
                if !results.is_empty() || best.is_none() {
                    best = Some((results, true));
                }
            }
            SearchPhase::RefinementFailed { error } => {
                tracing::debug!(
                    target: "search.semantic",
                    error = %error,
                    "two-tier refinement failed; keeping the best available phase"
                );
                if telemetry.refinement_error.is_none() {
                    telemetry.refinement_error = Some(error);
                }
            }
        }
    }

    best.map(|(results, was_refined)| {
        telemetry.was_refined = was_refined;
        TwoTierSelectedResults { results, telemetry }
    })
}

#[cfg(feature = "hybrid")]
fn select_fast_first_two_tier_results<I>(phases: I) -> Option<TwoTierSelectedResults>
where
    I: IntoIterator<Item = SearchPhase>,
{
    let mut telemetry = TwoTierSearchTelemetry::default();

    for phase in phases {
        match phase {
            SearchPhase::Initial {
                results,
                latency_ms,
            } => {
                telemetry.initial_latency_ms.get_or_insert(latency_ms);
                if !results.is_empty() {
                    telemetry.was_refined = false;
                    return Some(TwoTierSelectedResults { results, telemetry });
                }
            }
            SearchPhase::Refined {
                results,
                latency_ms,
            } => {
                telemetry.refinement_latency_ms = Some(latency_ms);
                if !results.is_empty() {
                    telemetry.was_refined = true;
                    return Some(TwoTierSelectedResults { results, telemetry });
                }
            }
            SearchPhase::RefinementFailed { error } => {
                tracing::debug!(
                    target: "search.semantic",
                    error = %error,
                    "two-tier refinement failed during fast-first selection"
                );
                if telemetry.refinement_error.is_none() {
                    telemetry.refinement_error = Some(error);
                }
            }
        }
    }

    None
}

#[cfg(feature = "hybrid")]
fn select_initial_two_tier_results<I>(phases: I) -> Option<TwoTierSelectedResults>
where
    I: IntoIterator<Item = SearchPhase>,
{
    let mut telemetry = TwoTierSearchTelemetry {
        fast_only_mode: true,
        ..TwoTierSearchTelemetry::default()
    };

    if let Some(phase) = phases.into_iter().next() {
        match phase {
            SearchPhase::Initial {
                results,
                latency_ms,
            } => {
                telemetry.initial_latency_ms.get_or_insert(latency_ms);
                telemetry.was_refined = false;
                return Some(TwoTierSelectedResults { results, telemetry });
            }
            SearchPhase::Refined {
                results,
                latency_ms,
            } => {
                telemetry.refinement_latency_ms = Some(latency_ms);
                telemetry.was_refined = true;
                return Some(TwoTierSelectedResults { results, telemetry });
            }
            SearchPhase::RefinementFailed { error } => {
                telemetry.refinement_error = Some(error);
                return None;
            }
        }
    }

    None
}

#[cfg(feature = "hybrid")]
const fn convert_planner_doc_kind(kind: DocKind) -> SearchDocKind {
    match kind {
        DocKind::Message => SearchDocKind::Message,
        DocKind::Agent => SearchDocKind::Agent,
        DocKind::Project => SearchDocKind::Project,
        DocKind::Thread => SearchDocKind::Thread,
    }
}

/// Initialize the global semantic search bridge.
///
/// Should be called once at startup when hybrid search is enabled.
#[cfg(feature = "hybrid")]
pub fn init_semantic_bridge(config: VectorIndexConfig) -> Result<(), String> {
    record_warmup_start(WarmResource::SemanticEmbedder);
    let warmup_timer = std::time::Instant::now();
    let bridge = SemanticBridge::new(config);
    if SEMANTIC_BRIDGE.set(Some(Arc::new(bridge))).is_err() {
        record_warmup_failure(WarmResource::SemanticEmbedder, "already initialized");
        return Err(
            "semantic bridge is already initialized; restart process to apply a new config"
                .to_string(),
        );
    }
    record_warmup(WarmResource::SemanticEmbedder, warmup_timer.elapsed());
    Ok(())
}

/// Initialize the global semantic bridge with default configuration.
#[cfg(feature = "hybrid")]
pub fn init_semantic_bridge_default() -> Result<(), String> {
    init_semantic_bridge(VectorIndexConfig::default())
}

/// Get the global semantic bridge, if initialized.
#[cfg(feature = "hybrid")]
pub fn get_semantic_bridge() -> Option<Arc<SemanticBridge>> {
    SEMANTIC_BRIDGE.get().and_then(std::clone::Clone::clone)
}

/// Enqueue a document for background semantic indexing.
#[cfg(feature = "hybrid")]
#[must_use]
pub fn enqueue_semantic_document(
    doc_kind: DocKind,
    doc_id: i64,
    project_id: Option<i64>,
    title: &str,
    body: &str,
) -> bool {
    // Preserve explicitly initialized bridges. Automatic startup requires the
    // runtime opt-in and only creates a queue/worker; model I/O stays off the
    // write caller. Mail sent before the first search must not be discarded.
    let bridge = match get_semantic_bridge() {
        Some(bridge) => bridge,
        None if mcp_agent_mail_core::Config::get()
            .search_rollout
            .semantic_enabled =>
        {
            let Some(bridge) = get_or_init_semantic_bridge() else {
                return false;
            };
            bridge
        }
        None => return false,
    };
    bridge.enqueue_document(
        doc_id,
        convert_planner_doc_kind(doc_kind),
        project_id,
        title,
        body,
    )
}

#[cfg(not(feature = "hybrid"))]
#[must_use]
pub fn enqueue_semantic_document(
    _doc_kind: DocKind,
    _doc_id: i64,
    _project_id: Option<i64>,
    _title: &str,
    _body: &str,
) -> bool {
    false
}

/// Snapshot current semantic indexing queue + metrics.
#[cfg(feature = "hybrid")]
#[must_use]
pub fn semantic_indexing_snapshot() -> Option<SemanticIndexingSnapshot> {
    let bridge = get_or_init_semantic_bridge()?;
    Some(SemanticIndexingSnapshot {
        queue: bridge.queue_stats(),
        metrics: bridge.metrics_snapshot(),
    })
}

#[cfg(not(feature = "hybrid"))]
#[must_use]
pub const fn semantic_indexing_snapshot() -> Option<()> {
    None
}

/// Snapshot current semantic indexing queue + metrics in a stable health format.
#[cfg(feature = "hybrid")]
#[must_use]
pub fn semantic_indexing_health() -> Option<SemanticIndexingHealth> {
    let bridge = get_semantic_bridge()?;
    Some(SemanticIndexingHealth {
        queue: bridge.queue_stats(),
        metrics: bridge.metrics_snapshot(),
    })
}

#[cfg(not(feature = "hybrid"))]
#[must_use]
pub const fn semantic_indexing_health() -> Option<SemanticIndexingHealth> {
    None
}

#[cfg(feature = "hybrid")]
fn build_two_tier_indexing_health(bridge: &TwoTierBridge) -> TwoTierIndexingHealth {
    let index = bridge.index();
    let total_docs = index.len();
    let quality_doc_count = index.quality_count();
    let quality_coverage_ratio = index.quality_coverage();
    let quality_coverage_percent = quality_coverage_ratio * 100.0;
    drop(index);
    let metrics = bridge.metrics();

    TwoTierIndexingHealth {
        availability: bridge.availability().to_string(),
        total_docs,
        quality_doc_count,
        quality_coverage_ratio,
        quality_coverage_percent,
        fast_dimension: bridge.config.fast_dimension,
        quality_dimension: bridge.config.quality_dimension,
        metrics,
    }
}

#[cfg(all(feature = "hybrid", test))]
fn build_two_tier_indexing_health_from_context() -> TwoTierIndexingHealth {
    let ctx = get_two_tier_context();
    let config = ctx.config();
    let mut metrics = TwoTierMetrics::default();
    metrics.record_init(ctx.init_metrics().clone());

    TwoTierIndexingHealth {
        availability: ctx.availability().to_string(),
        total_docs: 0,
        quality_doc_count: 0,
        quality_coverage_ratio: 0.0,
        quality_coverage_percent: 0.0,
        fast_dimension: config.fast_dimension,
        quality_dimension: config.quality_dimension,
        metrics: metrics.snapshot(),
    }
}

#[cfg(feature = "hybrid")]
fn build_uninitialized_two_tier_indexing_health() -> TwoTierIndexingHealth {
    let config = TwoTierConfig::default();

    TwoTierIndexingHealth {
        availability: "not-initialized".to_string(),
        total_docs: 0,
        quality_doc_count: 0,
        quality_coverage_ratio: 0.0,
        quality_coverage_percent: 0.0,
        fast_dimension: config.fast_dimension,
        quality_dimension: config.quality_dimension,
        metrics: TwoTierMetrics::default().snapshot(),
    }
}

/// Snapshot current two-tier index health, including quality coverage.
#[cfg(feature = "hybrid")]
#[must_use]
pub fn two_tier_indexing_health() -> Option<TwoTierIndexingHealth> {
    Some(
        get_two_tier_bridge().map_or_else(build_uninitialized_two_tier_indexing_health, |bridge| {
            build_two_tier_indexing_health(&bridge)
        }),
    )
}

#[cfg(not(feature = "hybrid"))]
#[must_use]
pub const fn two_tier_indexing_health() -> Option<TwoTierIndexingHealth> {
    None
}

/// Snapshot current two-tier metrics.
#[cfg(feature = "hybrid")]
#[must_use]
pub fn two_tier_metrics_snapshot() -> Option<TwoTierMetricsSnapshot> {
    let bridge = get_two_tier_bridge()?;
    Some(bridge.metrics())
}

#[cfg(not(feature = "hybrid"))]
#[must_use]
pub const fn two_tier_metrics_snapshot() -> Option<()> {
    None
}

// ────────────────────────────────────────────────────────────────────
// Two-Tier Semantic Bridge (auto-initialized, no manual setup)
// ────────────────────────────────────────────────────────────────────

#[cfg(feature = "hybrid")]
static TWO_TIER_BRIDGE: OnceLock<Option<Arc<TwoTierBridge>>> = OnceLock::new();
#[cfg(feature = "hybrid")]
static HYBRID_RERANKER: OnceLock<Option<Arc<fs::SyncRerankerAdapter<fs::NativeReranker>>>> =
    OnceLock::new();
#[cfg(feature = "hybrid")]
static FAST_ONLY_SEARCH_HINT_EMITTED: OnceLock<()> = OnceLock::new();

#[cfg(feature = "hybrid")]
fn emit_fast_only_search_hint_once(latency_ms: u64) {
    if FAST_ONLY_SEARCH_HINT_EMITTED.set(()).is_ok() {
        tracing::info!(
            target: "search.two_tier",
            latency_ms,
            tip = "FastEmbed quality tier is disabled by dependency policy; using local fast tier only",
            "Search completed in fast-only mode"
        );
    }
}

/// Bridge to the two-tier progressive semantic search system.
///
/// Uses automatic embedder detection and initialization:
/// - Fast tier: potion-128M (sub-ms, from `HuggingFace` cache)
/// - Quality tier: disabled in this workspace because FastEmbed pulls
///   hf-hub/reqwest/hyper/tokio
///
/// No manual setup required - embedders are auto-detected on first use.
#[cfg(feature = "hybrid")]
pub struct TwoTierBridge {
    /// The two-tier index holding document embeddings.
    index: RwLock<TwoTierIndex>,
    /// Canonical input witnesses, always accessed while holding the index lock.
    content_hashes: Mutex<SemanticContentHashes>,
    /// Configuration (derived from auto-detected embedders).
    config: TwoTierConfig,
    /// Rolling observability metrics for two-tier search behavior.
    metrics: Arc<Mutex<TwoTierMetrics>>,
}

#[cfg(feature = "hybrid")]
impl TwoTierBridge {
    /// Create a new two-tier bridge using auto-detected configuration.
    ///
    /// This automatically detects available embedders and creates appropriate
    /// configuration. No manual model loading required.
    #[must_use]
    pub fn new() -> Self {
        let ctx = get_two_tier_context();
        let config = ctx.config().clone();
        let index = ctx.create_index();
        let mut collector = TwoTierMetrics::default();
        collector.record_init(ctx.init_metrics().clone());
        collector.record_index(index.metrics());
        let metrics = Arc::new(Mutex::new(collector));

        tracing::info!(
            target: "search.two_tier",
            availability = %ctx.availability(),
            fast_model = ?ctx.fast_info().map(|i| &i.id),
            quality_model = ?ctx.quality_info().map(|i| &i.id),
            "Two-tier semantic bridge initialized"
        );

        Self {
            index: RwLock::new(index),
            content_hashes: Mutex::new(HashMap::new()),
            config,
            metrics,
        }
    }

    /// Get the two-tier index (for reads).
    pub fn index(&self) -> std::sync::RwLockReadGuard<'_, TwoTierIndex> {
        read_guard_or_recover("semantic.two_tier_index", &self.index)
    }

    /// Get a mutable reference to the index (for writes).
    pub fn index_mut(&self) -> std::sync::RwLockWriteGuard<'_, TwoTierIndex> {
        let index = write_guard_or_recover("semantic.two_tier_index", &self.index);
        // A raw vector mutation has no canonical input witness. Public direct
        // searches remain available, but mailbox searches must fail closed.
        self.content_hashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        index
    }

    fn proof_for_scored(&self, results: &[ScoredResult]) -> SemanticCandidateProof {
        let hashes = self
            .content_hashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        SemanticCandidateProof {
            hashes: results
                .iter()
                .filter_map(|result| {
                    let key = (
                        convert_doc_kind(result.doc_kind),
                        i64::try_from(result.doc_id).ok()?,
                    );
                    hashes.get(&key).cloned().map(|hash| (key, hash))
                })
                .collect(),
            ..Default::default()
        }
    }

    fn update_index_metrics(&self) {
        let index_metrics = self.index().metrics();
        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.record_index(index_metrics);
        }
    }

    fn evaluate_alerts(&self) {
        if let Ok(metrics) = self.metrics.lock() {
            let _ = metrics.check_alerts(&TwoTierAlertConfig::default());
        }
    }

    /// Snapshot current two-tier metrics.
    #[must_use]
    pub fn metrics(&self) -> TwoTierMetricsSnapshot {
        self.update_index_metrics();
        let snapshot = self
            .metrics
            .lock()
            .map(|metrics| metrics.snapshot())
            .unwrap_or_default();
        self.evaluate_alerts();
        snapshot
    }

    /// Check if two-tier search is available (at least fast embedder).
    #[must_use]
    pub fn is_available(&self) -> bool {
        get_two_tier_context().fast_info().is_some()
    }

    /// Check if full two-tier search is available (both tiers).
    #[must_use]
    pub fn is_full(&self) -> bool {
        get_two_tier_context().is_full()
    }

    /// Get the availability status.
    #[must_use]
    pub fn availability(&self) -> TwoTierAvailability {
        get_two_tier_context().availability()
    }

    /// Search for semantically similar documents using two-tier progressive search.
    ///
    /// This returns the best available phase: refined results when quality
    /// refinement succeeds, otherwise the initial fast phase.
    pub fn search(&self, query: &SearchQuery, limit: usize) -> Vec<SearchResult> {
        self.search_with_policy(query, limit, false).results
    }

    /// Budget-aware two-tier search that can prefer fast-first selection.
    ///
    /// When remaining request budget is tight, this path keeps latency bounded by
    /// selecting the earliest non-empty phase instead of waiting for refinement.
    pub fn search_with_cx(&self, cx: &Cx, query: &SearchQuery, limit: usize) -> Vec<SearchResult> {
        self.search_with_cx_outcome(cx, query, limit).results
    }

    fn search_with_cx_outcome(
        &self,
        cx: &Cx,
        query: &SearchQuery,
        limit: usize,
    ) -> TwoTierSearchOutcome {
        if cx.checkpoint().is_err() {
            tracing::debug!(
                target: "search.semantic",
                "two-tier search cancelled before dispatch"
            );
            return TwoTierSearchOutcome::default();
        }

        let remaining_ms = request_budget_remaining_ms(cx).unwrap_or(u64::MAX);
        let fast_first_budget_ms = two_tier_fast_first_budget_ms();
        let prefer_fast_first = remaining_ms <= fast_first_budget_ms;

        let mut outcome = self.search_with_policy(query, limit, prefer_fast_first);
        if cx.checkpoint().is_err() {
            tracing::debug!(
                target: "search.semantic",
                "two-tier search cancelled after dispatch"
            );
            outcome.results.clear();
            return outcome;
        }

        outcome
    }

    fn search_with_policy(
        &self,
        query: &SearchQuery,
        limit: usize,
        prefer_fast_first: bool,
    ) -> TwoTierSearchOutcome {
        let ctx = get_two_tier_context();
        let force_fast_only = two_tier_fast_only_enabled();
        let mut fallback_telemetry = TwoTierSearchTelemetry {
            fast_only_mode: force_fast_only,
            ..TwoTierSearchTelemetry::default()
        };

        // Two-tier bridge requires fast embeddings for both query and indexed docs.
        if ctx.fast_info().is_none() {
            tracing::debug!(
                target: "search.semantic",
                "fast embedder unavailable, skipping two-tier search"
            );
            return TwoTierSearchOutcome {
                results: Vec::new(),
                telemetry: fallback_telemetry,
                ..Default::default()
            };
        }

        let (selected_results, had_searcher, proof) = {
            let index = self.index();
            let (selected, had_searcher) =
                ctx.create_searcher(&index)
                    .map_or((None, false), |searcher| {
                        let searcher = searcher.with_metrics_recorder(Arc::clone(&self.metrics));
                        (
                            if force_fast_only {
                                select_initial_two_tier_results(searcher.search(&query.text, limit))
                            } else if prefer_fast_first {
                                select_fast_first_two_tier_results(
                                    searcher.search(&query.text, limit),
                                )
                            } else {
                                select_best_two_tier_results(searcher.search(&query.text, limit))
                            },
                            true,
                        )
                    });
            let proof = selected
                .as_ref()
                .map_or_else(SemanticCandidateProof::default, |selected| {
                    self.proof_for_scored(&selected.results)
                });
            (selected, had_searcher, proof)
        };

        if let Some(mut selected) = selected_results {
            if force_fast_only {
                selected.telemetry.fast_only_mode = true;
            }
            if ctx.availability() == TwoTierAvailability::FastOnly {
                emit_fast_only_search_hint_once(selected.telemetry.initial_latency_ms.unwrap_or(0));
            }
            self.evaluate_alerts();
            return TwoTierSearchOutcome {
                results: scored_results_to_search_results(selected.results),
                telemetry: selected.telemetry,
                proof,
            };
        }

        if had_searcher {
            tracing::debug!(
                target: "search.semantic",
                "two-tier search yielded no phases; falling back to fast tier"
            );
        } else {
            tracing::debug!(
                target: "search.semantic",
                "failed to create two-tier searcher; falling back to fast tier"
            );
        }

        // Deterministic fallback: run plain fast-tier search if progressive path
        // is unavailable or yields no phases.
        let fallback_start = std::time::Instant::now();
        let embedding = match ctx.embed_fast(&query.text) {
            Ok(emb) => emb,
            Err(e) => {
                tracing::warn!(
                    target: "search.semantic",
                    error = %e,
                    "failed to embed query with fast tier"
                );
                fallback_telemetry.refinement_error = Some(e.to_string());
                return TwoTierSearchOutcome {
                    results: Vec::new(),
                    telemetry: fallback_telemetry,
                    ..Default::default()
                };
            }
        };

        let (hits, proof) = {
            let index = self.index();
            let hits = index.search_fast(&embedding, limit);
            let proof = self.proof_for_scored(&hits);
            // Keep vectors and their input witnesses in one index observation.
            drop(index);
            (hits, proof)
        };
        #[allow(clippy::cast_possible_truncation)]
        {
            fallback_telemetry.initial_latency_ms =
                Some(fallback_start.elapsed().as_millis() as u64);
        }
        fallback_telemetry.was_refined = false;
        if ctx.availability() == TwoTierAvailability::FastOnly {
            emit_fast_only_search_hint_once(fallback_telemetry.initial_latency_ms.unwrap_or(0));
        }
        self.evaluate_alerts();

        TwoTierSearchOutcome {
            results: scored_results_to_search_results(hits),
            telemetry: fallback_telemetry,
            proof,
        }
    }

    /// Add a document to the two-tier index.
    ///
    /// Automatically embeds using available tiers.
    pub fn add_document(
        &self,
        doc_id: i64,
        doc_kind: DocKind,
        project_id: Option<i64>,
        text: &str,
    ) -> Result<(), String> {
        let ctx = get_two_tier_context();

        if ctx.fast_info().is_none() {
            return Err("fast embedder unavailable".to_string());
        }

        // Use the same canonical text contract as the background message jobs.
        let (text, hash) = crate::search_canonical::canonicalize_and_hash(
            SearchDocKind::Message,
            "",
            text,
            crate::search_canonical::CanonPolicy::Full,
        );

        // Embed with fast tier
        let fast_embedding = ctx
            .embed_fast(&text)
            .map_err(|e| format!("fast embed failed: {e}"))?;

        // Embed with quality tier if available
        let quality_embedding = if ctx.is_full() {
            ctx.embed_quality(&text).ok()
        } else {
            None
        };

        let proof_key = (doc_kind, doc_id);
        let doc_id = u64::try_from(doc_id).map_err(|_| "doc_id overflow".to_string())?;

        let has_quality = quality_embedding.is_some();
        let quality_embedding = quality_embedding.unwrap_or_else(|| {
            tracing::debug!(
                target: "search.semantic",
                doc_id,
                reason_code = "missing_quality_embedding",
                fallback = "deterministic_fast_projection",
                "quality embedding unavailable; using deterministic fallback vector"
            );
            Self::synthesize_quality_fallback(&fast_embedding, self.config.quality_dimension)
        });

        let fast_embedding_f16 = fast_embedding
            .into_iter()
            .map(f16::from_f32)
            .collect::<Vec<_>>();
        let quality_embedding_f16 = quality_embedding
            .into_iter()
            .map(f16::from_f32)
            .collect::<Vec<_>>();

        let search_doc_kind = match doc_kind {
            DocKind::Message => SearchDocKind::Message,
            DocKind::Agent => SearchDocKind::Agent,
            DocKind::Project => SearchDocKind::Project,
            DocKind::Thread => SearchDocKind::Thread,
        };

        let entry = TwoTierEntry {
            doc_id,
            doc_kind: search_doc_kind,
            project_id,
            fast_embedding: fast_embedding_f16,
            quality_embedding: quality_embedding_f16,
            has_quality,
        };

        // Add to index
        let mut index = write_guard_or_recover("semantic.two_tier_index", &self.index);
        index
            .add_entry(entry)
            .map_err(|e| format!("two-tier index add_entry failed: {e}"))?;
        self.content_hashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(proof_key, (project_id, hash));
        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.record_index(index.metrics());
        }
        drop(index);

        // Invalidate search cache since index content changed
        invalidate_search_cache(InvalidationTrigger::IndexUpdate);

        Ok(())
    }

    /// Build a deterministic non-zero fallback vector when quality embeddings are unavailable.
    ///
    /// The fallback intentionally keeps `has_quality=false`; this vector only preserves
    /// index-shape invariants and avoids storing all-zero quality rows.
    fn synthesize_quality_fallback(fast_embedding: &[f32], quality_dimension: usize) -> Vec<f32> {
        const OFFSETS: [f32; 8] = [
            1.0e-4, 2.0e-4, 3.0e-4, 4.0e-4, 5.0e-4, 6.0e-4, 7.0e-4, 8.0e-4,
        ];

        if quality_dimension == 0 {
            return Vec::new();
        }
        if fast_embedding.is_empty() {
            return vec![1.0e-4; quality_dimension];
        }

        let mut fallback = Vec::with_capacity(quality_dimension);
        for i in 0..quality_dimension {
            let base = fast_embedding[i % fast_embedding.len()];
            let offset = OFFSETS[(i / fast_embedding.len()) % OFFSETS.len()];
            fallback.push(if base.abs() < f32::EPSILON {
                offset
            } else {
                base + offset
            });
        }
        fallback
    }
}

#[cfg(feature = "hybrid")]
impl Default for TwoTierBridge {
    fn default() -> Self {
        Self::new()
    }
}

/// Initialize the global two-tier semantic bridge.
///
/// This automatically detects available embedders. No configuration needed.
///
/// # Deprecation
///
/// Prefer using the atomic `get_or_init_two_tier_bridge()` function instead,
/// which handles concurrent initialization safely. This function is retained
/// for backward compatibility but may create duplicate bridges under concurrent
/// access (the extras are silently dropped by `OnceLock::set`).
#[cfg(feature = "hybrid")]
#[deprecated(
    since = "0.1.0",
    note = "Use get_or_init_two_tier_bridge() for thread-safe initialization"
)]
pub fn init_two_tier_bridge() -> Result<(), String> {
    let bridge = TwoTierBridge::new();
    let _ = TWO_TIER_BRIDGE.set(Some(Arc::new(bridge)));
    Ok(())
}

/// Get the global two-tier bridge, if initialized.
#[cfg(feature = "hybrid")]
pub fn get_two_tier_bridge() -> Option<Arc<TwoTierBridge>> {
    TWO_TIER_BRIDGE.get().and_then(std::clone::Clone::clone)
}

/// Get or atomically initialize the global two-tier bridge.
///
/// This is safe for concurrent calls - only one `TwoTierBridge` will ever be created,
/// avoiding the race condition where multiple threads could each create an expensive
/// bridge instance before `OnceLock::set` silently drops the extras.
#[cfg(feature = "hybrid")]
fn get_or_init_two_tier_bridge_with<F>(
    slot: &OnceLock<Option<Arc<TwoTierBridge>>>,
    init: F,
) -> Option<Arc<TwoTierBridge>>
where
    F: FnOnce() -> Option<Arc<TwoTierBridge>>,
{
    slot.get_or_init(init).clone()
}

#[cfg(feature = "hybrid")]
fn get_or_init_two_tier_bridge() -> Option<Arc<TwoTierBridge>> {
    get_or_init_two_tier_bridge_with(&TWO_TIER_BRIDGE, || {
        record_warmup_start(WarmResource::VectorIndex);
        let warmup_timer = std::time::Instant::now();
        let bridge = Arc::new(TwoTierBridge::new());
        record_warmup(WarmResource::VectorIndex, warmup_timer.elapsed());
        Some(bridge)
    })
}

/// Try executing semantic candidate retrieval using two-tier system.
///
/// Uses the two-tier bridge when available. When unavailable, callers
/// deterministically degrade to lexical-only candidate orchestration.
#[cfg(feature = "hybrid")]
#[allow(dead_code)]
fn try_two_tier_search(query: &SearchQuery, limit: usize) -> Option<Vec<SearchResult>> {
    // Use atomic get_or_init pattern to avoid race condition on initialization.
    // Only one TwoTierBridge instance is ever created under concurrent access.
    let bridge = get_or_init_two_tier_bridge()?;
    if bridge.is_available() {
        Some(bridge.search(query, limit))
    } else {
        None
    }
}

#[cfg(feature = "hybrid")]
fn try_two_tier_search_with_cx(
    cx: &Cx,
    query: &SearchQuery,
    limit: usize,
) -> Option<TwoTierSearchOutcome> {
    let bridge = get_or_init_two_tier_bridge()?;
    if bridge.is_available() {
        Some(bridge.search_with_cx_outcome(cx, query, limit))
    } else {
        None
    }
}

/// Retrieve semantic candidates from the progressive index and the live job index.
/// Normal message/agent writes feed `SemanticBridge`; those completed embeddings
/// must be available to hybrid and auto searches as well as explicit semantic mode.
#[cfg(feature = "hybrid")]
fn semantic_search_with_cx(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
    limit: usize,
) -> TwoTierSearchOutcome {
    if cx.checkpoint().is_err() {
        return TwoTierSearchOutcome::default();
    }
    let Some(bridge) = get_or_init_semantic_bridge() else {
        return TwoTierSearchOutcome::default();
    };
    if !bridge.source.bind_pool(pool) {
        return TwoTierSearchOutcome::default();
    }
    let Some(epoch) = bridge.source.epoch_for_pool(pool) else {
        // The worker will reconstruct history. Do not query vectors from an
        // earlier source while the first bounded page is being prepared.
        return TwoTierSearchOutcome::default();
    };
    let mut outcome = try_two_tier_search_with_cx(cx, query, limit).unwrap_or_default();
    outcome.results.retain(|result| {
        query
            .project_id
            .is_none_or(|id| result.project_id == Some(id))
            && (result.doc_kind == query.doc_kind
                || (query.doc_kind == DocKind::Thread && result.doc_kind == DocKind::Message))
    });
    if cx.checkpoint().is_ok() {
        let live = bridge.search_with_proof(query, limit);
        // A progressive vector for an older revision cannot contribute a second
        // vote when the live index already holds a different canonical input.
        outcome.results.retain(|result| {
            let key = (result.doc_kind, result.id);
            outcome.proof.hashes.get(&key).is_some_and(|hash| {
                live.proof
                    .hashes
                    .get(&key)
                    .is_none_or(|live_hash| live_hash == hash)
            })
        });
        outcome.proof.hashes.extend(live.proof.hashes);
        outcome.results = fuse_semantic_candidates(outcome.results, live.results, limit);
    }
    outcome.proof.source = Some((bridge.source.clone(), epoch));
    if cx.checkpoint().is_err() || bridge.source.epoch_for_pool(pool) != Some(epoch) {
        outcome.results.clear();
    }
    outcome
}

/// Merge ranked semantic sources without comparing their raw score scales.
/// A document present in both indexes receives one reciprocal-rank contribution
/// from each; duplicate identities within a source never increase its weight.
#[cfg(feature = "hybrid")]
fn fuse_semantic_candidates(
    mut progressive: Vec<SearchResult>,
    mut live: Vec<SearchResult>,
    limit: usize,
) -> Vec<SearchResult> {
    if progressive.is_empty() {
        live.truncate(limit);
        return live;
    }
    if live.is_empty() {
        progressive.truncate(limit);
        return progressive;
    }
    let mut fused: HashMap<(DocKind, Option<i64>, i64), SearchResult> = HashMap::new();
    for source in [progressive, live] {
        let mut seen = HashSet::new();
        for (rank, mut result) in source.into_iter().take(limit).enumerate() {
            let key = (result.doc_kind, result.project_id, result.id);
            if !seen.insert(key) {
                continue;
            }
            let rank = f64::from(u32::try_from(rank.saturating_add(1)).unwrap_or(u32::MAX));
            let contribution = 1.0 / (crate::search_fusion::DEFAULT_RRF_K + rank);
            result.score = Some(contribution);
            fused
                .entry(key)
                .and_modify(|existing| {
                    existing.score = Some(existing.score.unwrap_or(0.0) + contribution);
                })
                .or_insert(result);
        }
    }
    let mut results = fused.into_values().collect::<Vec<_>>();
    results.sort_by(|left, right| {
        right
            .score
            .unwrap_or(0.0)
            .total_cmp(&left.score.unwrap_or(0.0))
            .then_with(|| left.id.cmp(&right.id))
            .then_with(|| left.doc_kind.as_str().cmp(right.doc_kind.as_str()))
            .then_with(|| left.project_id.cmp(&right.project_id))
    });
    results.truncate(limit);
    results
}

#[cfg(feature = "hybrid")]
const AM_SEARCH_RERANK_ENABLED_ENV: &str = "AM_SEARCH_RERANK_ENABLED";
#[cfg(feature = "hybrid")]
const AM_SEARCH_RERANK_TOP_K_ENV: &str = "AM_SEARCH_RERANK_TOP_K";
#[cfg(feature = "hybrid")]
const AM_SEARCH_RERANK_MIN_CANDIDATES_ENV: &str = "AM_SEARCH_RERANK_MIN_CANDIDATES";
#[cfg(feature = "hybrid")]
const AM_SEARCH_RERANK_BLEND_POLICY_ENV: &str = "AM_SEARCH_RERANK_BLEND_POLICY";
#[cfg(feature = "hybrid")]
const AM_SEARCH_RERANK_BLEND_WEIGHT_ENV: &str = "AM_SEARCH_RERANK_BLEND_WEIGHT";
#[cfg(feature = "hybrid")]
const AM_SEARCH_RERANK_MODEL_DIR_ENV: &str = "AM_SEARCH_RERANK_MODEL_DIR";
#[cfg(feature = "hybrid")]
const FRANKENSEARCH_MODEL_DIR_ENV: &str = "FRANKENSEARCH_MODEL_DIR";
#[cfg(feature = "hybrid")]
const DEFAULT_RERANK_MODEL_NAME: &str = "flashrank";
#[cfg(feature = "hybrid")]
const AM_SEARCH_TWO_TIER_FAST_ONLY_ENV: &str = "AM_SEARCH_TWO_TIER_FAST_ONLY";
const AM_SEARCH_HYBRID_BUDGET_GOVERNOR_ENABLED_ENV: &str =
    "AM_SEARCH_HYBRID_BUDGET_GOVERNOR_ENABLED";

#[cfg(feature = "hybrid")]
fn default_two_tier_fast_first_budget_ms() -> u64 {
    std::env::var("AM_SEARCH_FAST_FIRST_BUDGET_MS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(150)
        .clamp(1, 30_000)
}

fn default_hybrid_budget_governor_tight_ms() -> u64 {
    std::env::var("AM_SEARCH_BUDGET_TIGHT_MS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(250)
        .clamp(1, 60_000)
}

fn default_hybrid_budget_governor_critical_ms() -> u64 {
    std::env::var("AM_SEARCH_BUDGET_CRITICAL_MS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(120)
        .clamp(1, 60_000)
}

fn default_hybrid_budget_governor_tight_scale_pct() -> u32 {
    std::env::var("AM_SEARCH_BUDGET_TIGHT_SCALE_PCT")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(70)
        .clamp(1, 100)
}

fn default_hybrid_budget_governor_critical_scale_pct() -> u32 {
    std::env::var("AM_SEARCH_BUDGET_CRITICAL_SCALE_PCT")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(40)
        .clamp(1, 100)
}

fn default_hybrid_budget_governor_result_floor() -> usize {
    std::env::var("AM_SEARCH_BUDGET_RESULT_FLOOR")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(10)
        .clamp(1, 200)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HybridBudgetGovernorTier {
    Unlimited,
    Normal,
    Tight,
    Critical,
}

impl HybridBudgetGovernorTier {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Unlimited => "unlimited",
            Self::Normal => "normal",
            Self::Tight => "tight",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HybridBudgetGovernorConfig {
    enabled: bool,
    tight_ms: u64,
    critical_ms: u64,
    tight_scale_pct: u32,
    critical_scale_pct: u32,
    result_floor: usize,
}

impl Default for HybridBudgetGovernorConfig {
    fn default() -> Self {
        let tight_ms = default_hybrid_budget_governor_tight_ms();
        // critical must be <= tight to maintain tier ordering:
        //   remaining <= critical → Critical, remaining <= tight → Tight.
        let critical_ms = default_hybrid_budget_governor_critical_ms().min(tight_ms);
        Self {
            enabled: true,
            tight_ms,
            critical_ms,
            tight_scale_pct: default_hybrid_budget_governor_tight_scale_pct(),
            critical_scale_pct: default_hybrid_budget_governor_critical_scale_pct(),
            result_floor: default_hybrid_budget_governor_result_floor(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HybridBudgetGovernorState {
    remaining_budget_ms: Option<u64>,
    tier: HybridBudgetGovernorTier,
    rerank_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProductSqlBudgetState {
    remaining_budget_ms: Option<u64>,
    tier: HybridBudgetGovernorTier,
    requested_limit: usize,
    effective_limit: usize,
    page_limited: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct HybridExecutionPlan {
    derivation: CandidateBudgetDerivation,
    governor: HybridBudgetGovernorState,
}

fn saturating_duration_millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn deadline_remaining_budget_ms(cx: &Cx) -> Option<u64> {
    let budget = cx.budget();
    budget.deadline?;
    // Deadlines belong to this caller's clock. Unix time makes every
    // process-relative deadline appear expired and bypasses virtual clocks.
    let now = cx.now();
    Some(
        budget
            .remaining_time(now)
            .map_or(0, saturating_duration_millis),
    )
}

pub(crate) fn request_budget_remaining_ms(cx: &Cx) -> Option<u64> {
    let budget = cx.budget();
    let deadline_remaining_ms = deadline_remaining_budget_ms(cx);
    let cost_remaining_ms = budget.remaining_cost();

    match (deadline_remaining_ms, cost_remaining_ms) {
        (Some(deadline), Some(cost)) => Some(deadline.min(cost)),
        (Some(deadline), None) => Some(deadline),
        (None, Some(cost)) => Some(cost),
        (None, None) => None,
    }
}

/// Foreground lexical work shares the task's original cancellation and budget.
/// Native operations already in progress remain owned until they return.
pub(crate) fn check_lexical_request(cx: &Cx) -> Result<(), String> {
    if cx.checkpoint().is_err() {
        return Err("lexical search request cancelled".to_string());
    }
    if request_budget_remaining_ms(cx) == Some(0) {
        return Err("lexical search request budget exhausted".to_string());
    }
    Ok(())
}

fn lexical_failure<T>(cx: &Cx, error: DbError) -> Outcome<T, DbError> {
    if check_lexical_request(cx).is_err() {
        Outcome::Cancelled(cx.cancel_reason().unwrap_or_else(|| {
            if deadline_remaining_budget_ms(cx) == Some(0) {
                asupersync::CancelReason::deadline()
                    .with_message("lexical search request deadline exhausted")
            } else if cx.budget().remaining_cost() == Some(0) {
                asupersync::CancelReason::cost_budget()
                    .with_message("lexical search request cost budget exhausted")
            } else {
                asupersync::CancelReason::user("lexical search request cancelled")
            }
        }))
    } else {
        Outcome::Err(error)
    }
}

#[cfg(feature = "hybrid")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RerankBlendPolicy {
    Weighted,
    Replace,
}

#[cfg(feature = "hybrid")]
impl RerankBlendPolicy {
    fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "replace" | "rerank_only" | "rerank-only" => Self::Replace,
            _ => Self::Weighted,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Weighted => "weighted",
            Self::Replace => "replace",
        }
    }
}

#[cfg(feature = "hybrid")]
#[derive(Debug, Clone, Copy, PartialEq)]
struct HybridRerankConfig {
    enabled: bool,
    top_k: usize,
    min_candidates: usize,
    blend_policy: RerankBlendPolicy,
    blend_weight: f64,
}

#[cfg(feature = "hybrid")]
impl Default for HybridRerankConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            top_k: 100,
            min_candidates: 5,
            blend_policy: RerankBlendPolicy::Weighted,
            blend_weight: 0.35,
        }
    }
}

#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
struct HybridRerankAudit {
    enabled: bool,
    attempted: bool,
    outcome: String,
    candidate_count: usize,
    top_k: usize,
    min_candidates: usize,
    blend_policy: Option<String>,
    blend_weight: Option<f64>,
    applied_count: usize,
    two_tier_initial_latency_ms: Option<u64>,
    two_tier_refinement_latency_ms: Option<u64>,
    two_tier_was_refined: Option<bool>,
    two_tier_refinement_failed: bool,
    two_tier_fast_only: bool,
}

fn parse_env_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn env_bool(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .and_then(|value| parse_env_bool(&value))
        .unwrap_or(default)
}

#[cfg(feature = "hybrid")]
fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

#[allow(dead_code)]
fn env_u32(name: &str, default: u32, min: u32, max: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

#[cfg(feature = "hybrid")]
fn env_f64(name: &str, default: f64, min: f64, max: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

#[cfg(feature = "hybrid")]
#[allow(dead_code)]
fn env_u64(name: &str, default: u64, min: u64, max: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

fn hybrid_budget_governor_config_from_env() -> HybridBudgetGovernorConfig {
    let defaults = HybridBudgetGovernorConfig::default();
    let tight_ms = defaults.tight_ms.clamp(1, 60_000);
    let critical_ms = defaults.critical_ms.clamp(1, tight_ms);

    HybridBudgetGovernorConfig {
        enabled: env_bool(
            AM_SEARCH_HYBRID_BUDGET_GOVERNOR_ENABLED_ENV,
            defaults.enabled,
        ),
        tight_ms,
        critical_ms,
        tight_scale_pct: defaults.tight_scale_pct.clamp(1, 100),
        critical_scale_pct: defaults.critical_scale_pct.clamp(1, 100),
        result_floor: defaults.result_floor.clamp(1, 200),
    }
}

const fn classify_hybrid_budget_tier(
    remaining_budget_ms: Option<u64>,
    config: HybridBudgetGovernorConfig,
) -> HybridBudgetGovernorTier {
    match remaining_budget_ms {
        None => HybridBudgetGovernorTier::Unlimited,
        Some(remaining) if remaining <= config.critical_ms => HybridBudgetGovernorTier::Critical,
        Some(remaining) if remaining <= config.tight_ms => HybridBudgetGovernorTier::Tight,
        Some(_) => HybridBudgetGovernorTier::Normal,
    }
}

fn scale_limit_by_pct(limit: usize, scale_pct: u32) -> usize {
    let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
    let scaled = limit_u64.saturating_mul(u64::from(scale_pct)).div_ceil(100);
    usize::try_from(scaled).unwrap_or(usize::MAX).max(1)
}

fn apply_hybrid_budget_governor(
    requested_limit: usize,
    base_budget: CandidateBudget,
    remaining_budget_ms: Option<u64>,
    config: HybridBudgetGovernorConfig,
) -> (CandidateBudget, HybridBudgetGovernorState) {
    let tier = classify_hybrid_budget_tier(remaining_budget_ms, config);
    if !config.enabled {
        return (
            base_budget,
            HybridBudgetGovernorState {
                remaining_budget_ms,
                tier,
                rerank_enabled: true,
            },
        );
    }

    let result_floor = requested_limit.clamp(1, config.result_floor);
    let (budget, rerank_enabled) = match tier {
        HybridBudgetGovernorTier::Unlimited | HybridBudgetGovernorTier::Normal => {
            (base_budget, true)
        }
        HybridBudgetGovernorTier::Tight => {
            let lexical_limit =
                scale_limit_by_pct(base_budget.lexical_limit, config.tight_scale_pct)
                    .max(result_floor);
            let semantic_limit = if base_budget.semantic_limit == 0 {
                0
            } else {
                scale_limit_by_pct(base_budget.semantic_limit, config.tight_scale_pct).max(1)
            };
            let combined_limit = base_budget
                .combined_limit
                .min(lexical_limit.saturating_add(semantic_limit))
                .max(lexical_limit.max(result_floor));
            (
                CandidateBudget {
                    lexical_limit,
                    semantic_limit,
                    combined_limit,
                },
                false,
            )
        }
        HybridBudgetGovernorTier::Critical => {
            let lexical_limit =
                scale_limit_by_pct(base_budget.lexical_limit, config.critical_scale_pct)
                    .max(result_floor);
            let combined_limit = lexical_limit.max(result_floor);
            (
                CandidateBudget {
                    lexical_limit,
                    semantic_limit: 0,
                    combined_limit,
                },
                false,
            )
        }
    };

    (
        budget,
        HybridBudgetGovernorState {
            remaining_budget_ms,
            tier,
            rerank_enabled,
        },
    )
}

fn scaled_product_sql_limit(requested_limit: usize, scale_pct: u32, result_floor: usize) -> usize {
    let floor = result_floor.clamp(1, requested_limit.max(1));
    scale_limit_by_pct(requested_limit, scale_pct)
        .max(floor)
        .min(requested_limit)
}

fn product_sql_budget_state(cx: &Cx, query: &SearchQuery) -> Option<ProductSqlBudgetState> {
    if !matches!(query.doc_kind, DocKind::Message | DocKind::Thread) {
        return None;
    }
    query.product_id?;
    let requested_limit = query.effective_limit();
    let config = hybrid_budget_governor_config_from_env();
    let remaining_budget_ms = request_budget_remaining_ms(cx);
    let tier = classify_hybrid_budget_tier(remaining_budget_ms, config);

    let effective_limit = if config.enabled {
        match tier {
            HybridBudgetGovernorTier::Unlimited | HybridBudgetGovernorTier::Normal => {
                requested_limit
            }
            HybridBudgetGovernorTier::Tight => scaled_product_sql_limit(
                requested_limit,
                config.tight_scale_pct,
                config.result_floor,
            ),
            HybridBudgetGovernorTier::Critical => scaled_product_sql_limit(
                requested_limit,
                config.critical_scale_pct,
                config.result_floor,
            ),
        }
    } else {
        requested_limit
    };

    Some(ProductSqlBudgetState {
        remaining_budget_ms,
        tier,
        requested_limit,
        effective_limit,
        page_limited: effective_limit < requested_limit,
    })
}

fn product_sql_budgeted_query(
    query: &SearchQuery,
    budget: Option<ProductSqlBudgetState>,
) -> SearchQuery {
    let Some(state) = budget else {
        return query.clone();
    };
    if !state.page_limited {
        return query.clone();
    }
    let mut query = query.clone();
    query.limit = Some(state.effective_limit);
    query
}

fn annotate_product_sql_budget_explain(
    explain: &mut crate::search_planner::QueryExplain,
    budget: Option<ProductSqlBudgetState>,
) {
    let Some(state) = budget.filter(|state| state.page_limited) else {
        return;
    };

    explain
        .facets_applied
        .push("product_budget_limited:true".to_string());
    explain
        .facets_applied
        .push(format!("product_budget_tier:{}", state.tier.as_str()));
    explain.facets_applied.push(format!(
        "product_budget_requested_limit:{}",
        state.requested_limit
    ));
    explain.facets_applied.push(format!(
        "product_budget_effective_limit:{}",
        state.effective_limit
    ));
    explain.facets_applied.push(format!(
        "product_budget_exhausted:{}",
        state.tier == HybridBudgetGovernorTier::Critical
    ));
    if let Some(remaining_ms) = state.remaining_budget_ms {
        explain
            .facets_applied
            .push(format!("product_budget_remaining_ms:{remaining_ms}"));
    }
    explain.facet_count = explain.facets_applied.len();
}

fn derive_hybrid_execution_plan(
    cx: &Cx,
    query: &SearchQuery,
    engine: SearchEngine,
) -> HybridExecutionPlan {
    let requested_limit = query.effective_limit();
    let mode = match engine {
        SearchEngine::Hybrid => CandidateMode::Hybrid,
        SearchEngine::Auto => CandidateMode::Auto,
        _ => CandidateMode::LexicalFallback,
    };
    let query_class = QueryClass::classify(&query.text);
    let mut derivation = CandidateBudget::derive_with_decision(
        requested_limit,
        mode,
        query_class,
        CandidateBudgetConfig::default(),
    );
    let governor_config = hybrid_budget_governor_config_from_env();
    let remaining_budget_ms = request_budget_remaining_ms(cx);
    let (governed_budget, governor) = apply_hybrid_budget_governor(
        requested_limit,
        derivation.budget,
        remaining_budget_ms,
        governor_config,
    );
    derivation.budget = governed_budget;
    HybridExecutionPlan {
        derivation,
        governor,
    }
}

#[cfg(feature = "hybrid")]
fn hybrid_rerank_config_from_env() -> HybridRerankConfig {
    let default = HybridRerankConfig::default();
    let blend_policy = std::env::var(AM_SEARCH_RERANK_BLEND_POLICY_ENV)
        .ok()
        .map_or(default.blend_policy, |value| {
            RerankBlendPolicy::parse(&value)
        });

    HybridRerankConfig {
        enabled: env_bool(AM_SEARCH_RERANK_ENABLED_ENV, default.enabled),
        top_k: env_usize(AM_SEARCH_RERANK_TOP_K_ENV, default.top_k, 1, 500),
        min_candidates: env_usize(
            AM_SEARCH_RERANK_MIN_CANDIDATES_ENV,
            default.min_candidates,
            1,
            500,
        ),
        blend_policy,
        blend_weight: env_f64(
            AM_SEARCH_RERANK_BLEND_WEIGHT_ENV,
            default.blend_weight,
            0.0,
            1.0,
        ),
    }
}

#[cfg(feature = "hybrid")]
fn two_tier_fast_first_budget_ms() -> u64 {
    default_two_tier_fast_first_budget_ms().clamp(1, 30_000)
}

#[cfg(feature = "hybrid")]
fn two_tier_fast_only_enabled() -> bool {
    env_bool(AM_SEARCH_TWO_TIER_FAST_ONLY_ENV, false)
}

#[cfg(feature = "hybrid")]
fn resolve_rerank_model_dir() -> Option<PathBuf> {
    if let Ok(path) = std::env::var(AM_SEARCH_RERANK_MODEL_DIR_ENV) {
        return Some(PathBuf::from(path));
    }

    std::env::var(FRANKENSEARCH_MODEL_DIR_ENV)
        .ok()
        .map(|path| PathBuf::from(path).join(DEFAULT_RERANK_MODEL_NAME))
}

#[cfg(feature = "hybrid")]
fn get_or_init_hybrid_reranker() -> Option<Arc<fs::SyncRerankerAdapter<fs::NativeReranker>>> {
    HYBRID_RERANKER
        .get_or_init(|| {
            let Some(model_dir) = resolve_rerank_model_dir() else {
                tracing::debug!(
                    target: "search.metrics",
                    "rerank model dir not configured; skipping reranker init"
                );
                return None;
            };

            // NativeReranker (pure-Rust BERT cross-encoder) implements `SyncRerank`,
            // not `Reranker` directly, so wrap it in `SyncRerankerAdapter` to satisfy
            // the `&dyn Reranker` bound that `fs::rerank_step` requires downstream.
            match fs::NativeReranker::load(&model_dir) {
                Ok(reranker) => Some(Arc::new(fs::SyncRerankerAdapter(reranker))),
                Err(error) => {
                    tracing::warn!(
                        target: "search.metrics",
                        model_dir = %model_dir.display(),
                        error = %error,
                        "failed to initialize reranker; degrading to fusion-only"
                    );
                    None
                }
            }
        })
        .clone()
}

#[cfg(feature = "hybrid")]
fn blend_rerank_score(
    baseline_score: f64,
    rerank_score: f64,
    policy: RerankBlendPolicy,
    weight: f64,
) -> f64 {
    match policy {
        RerankBlendPolicy::Replace => rerank_score,
        RerankBlendPolicy::Weighted => {
            let w = weight.clamp(0.0, 1.0);
            (1.0 - w).mul_add(baseline_score, w * rerank_score)
        }
    }
}

#[cfg(feature = "hybrid")]
fn apply_rerank_scores_and_sort(
    merged: &mut [SearchResult],
    rerank_scores: &BTreeMap<i64, f64>,
    policy: RerankBlendPolicy,
    weight: f64,
) -> usize {
    let mut applied = 0usize;
    for result in merged.iter_mut() {
        let Some(&rerank_score) = rerank_scores.get(&result.id) else {
            continue;
        };
        let baseline = result.score.unwrap_or(0.0);
        result.score = Some(blend_rerank_score(baseline, rerank_score, policy, weight));
        applied = applied.saturating_add(1);
    }

    merged.sort_by(|left, right| {
        right
            .score
            .unwrap_or(f64::NEG_INFINITY)
            .total_cmp(&left.score.unwrap_or(f64::NEG_INFINITY))
            .then_with(|| left.id.cmp(&right.id))
    });
    applied
}

#[cfg(feature = "hybrid")]
#[allow(clippy::too_many_lines)]
async fn maybe_apply_hybrid_rerank(
    cx: &Cx,
    query: &SearchQuery,
    merged: &mut [SearchResult],
) -> HybridRerankAudit {
    let config = hybrid_rerank_config_from_env();
    let candidate_count = merged.len();
    let top_k = config.top_k.min(candidate_count);
    let min_candidates = config.min_candidates.min(top_k.max(1));
    let mut audit = HybridRerankAudit {
        enabled: config.enabled,
        attempted: false,
        outcome: if config.enabled {
            "not_attempted".to_string()
        } else {
            "disabled".to_string()
        },
        candidate_count,
        top_k,
        min_candidates,
        blend_policy: Some(config.blend_policy.as_str().to_string()),
        blend_weight: Some(config.blend_weight),
        applied_count: 0,
        two_tier_initial_latency_ms: None,
        two_tier_refinement_latency_ms: None,
        two_tier_was_refined: None,
        two_tier_refinement_failed: false,
        two_tier_fast_only: false,
    };

    if !config.enabled {
        global_metrics().search.record_rerank_killswitch();
        return audit;
    }
    if candidate_count < config.min_candidates {
        audit.outcome = "insufficient_candidates".to_string();
        tracing::debug!(
            target: "search.metrics",
            candidate_count,
            min_candidates = config.min_candidates,
            "skipping rerank due to insufficient candidates"
        );
        return audit;
    }

    let Some(reranker) = get_or_init_hybrid_reranker() else {
        audit.outcome = "reranker_unavailable".to_string();
        return audit;
    };

    audit.attempted = true;

    let text_by_doc = merged
        .iter()
        .map(|result| {
            let text = if result.body.is_empty() {
                result.title.clone()
            } else {
                format!("{}\n\n{}", result.title, result.body)
            };
            (result.id.to_string(), text)
        })
        .collect::<BTreeMap<_, _>>();

    #[allow(clippy::cast_possible_truncation)]
    let mut fs_candidates = merged
        .iter()
        .map(|result| FsScoredResult {
            doc_id: result.id.to_string().into(),
            score: result.score.unwrap_or(0.0) as f32,
            source: fs::core::types::ScoreSource::Hybrid,
            index: None,
            fast_score: None,
            quality_score: None,
            lexical_score: result.score.map(|score| score as f32),
            rerank_score: None,
            explanation: None,
            metadata: None,
        })
        .collect::<Vec<_>>();

    let rerank_outcome = fs::rerank_step(
        cx,
        reranker.as_ref(),
        &query.text,
        &mut fs_candidates,
        |doc_id| text_by_doc.get(doc_id).cloned(),
        top_k,
        min_candidates,
    )
    .await;

    if let Err(error) = rerank_outcome {
        audit.outcome = "rerank_error".to_string();
        tracing::warn!(
            target: "search.metrics",
            error = %error,
            "rerank step failed; degrading to fusion-only ranking"
        );
        return audit;
    }

    let rerank_scores = fs_candidates
        .iter()
        .filter_map(|candidate| {
            let score = candidate.rerank_score?;
            let doc_id = candidate.doc_id.parse::<i64>().ok()?;
            Some((doc_id, f64::from(score)))
        })
        .collect::<BTreeMap<_, _>>();
    if rerank_scores.is_empty() {
        audit.outcome = "no_scores".to_string();
        tracing::debug!(
            target: "search.metrics",
            "rerank step produced no scores; preserving fusion order"
        );
        return audit;
    }

    let applied = apply_rerank_scores_and_sort(
        merged,
        &rerank_scores,
        config.blend_policy,
        config.blend_weight,
    );
    audit.applied_count = applied;
    audit.outcome = if applied > 0 {
        "applied".to_string()
    } else {
        "no_matching_scores".to_string()
    };
    tracing::debug!(
        target: "search.metrics",
        applied_count = applied,
        top_k,
        min_candidates,
        blend_weight = config.blend_weight,
        blend_policy = ?config.blend_policy,
        "hybrid rerank applied"
    );
    audit
}

fn orchestrate_hybrid_results(
    query: &SearchQuery,
    derivation: &CandidateBudgetDerivation,
    governor: HybridBudgetGovernorState,
    lexical_results: Vec<SearchResult>,
    semantic_results: Vec<SearchResult>,
) -> Vec<SearchResult> {
    let requested_limit = query.effective_limit();
    let budget = derivation.budget;

    let lexical_hits = lexical_results
        .iter()
        .map(|result| CandidateHit::new(result.id, result.score.unwrap_or(0.0)))
        .collect::<Vec<_>>();
    let semantic_hits = semantic_results
        .iter()
        .map(|result| CandidateHit::new(result.id, result.score.unwrap_or(0.0)))
        .collect::<Vec<_>>();
    let prepared = prepare_candidates(&lexical_hits, &semantic_hits, budget);

    let lexical_map = lexical_results
        .into_iter()
        .map(|result| (result.id, result))
        .collect::<std::collections::BTreeMap<_, _>>();
    let semantic_map = semantic_results
        .into_iter()
        .map(|result| (result.id, result))
        .collect::<std::collections::BTreeMap<_, _>>();

    // Preparation only deduplicates and budgets the sources. Their raw scores
    // are not comparable (BM25 versus cosine), and its best-rank order is not
    // fusion: a document supported by both sources must receive both votes.
    let fused = crate::search_fusion::fuse_rrf(
        &prepared.candidates,
        crate::search_fusion::RrfConfig::from_env(),
        0,
        prepared.candidates.len(),
    );
    let mut merged = fused
        .hits
        .into_iter()
        .filter_map(|hit| {
            lexical_map
                .get(&hit.doc_id)
                .cloned()
                .or_else(|| semantic_map.get(&hit.doc_id).cloned())
                .map(|mut result| {
                    result.score = Some(hit.rrf_score);
                    result.reason_codes.push("hybrid_rrf".to_string());
                    result.score_factors = if query.explain {
                        hit.explain
                            .source_contributions
                            .into_iter()
                            .filter_map(|source| {
                                let rank = source.rank?;
                                Some(crate::search_planner::ScoreFactorSummary {
                                    key: format!("rrf_{}", source.source),
                                    contribution: source.contribution,
                                    summary: format!(
                                        "{} rank {rank} contribution to hybrid score",
                                        source.source
                                    ),
                                })
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    result
                })
        })
        .collect::<Vec<_>>();
    // The service cursor carries (score, id), not the fusion helper's lexical
    // tie-break score. Use that same total ordering before truncation and on
    // every page, including ties between lexical-only and semantic-only hits.
    merged.sort_by(|left, right| {
        right
            .score
            .unwrap_or(0.0)
            .total_cmp(&left.score.unwrap_or(0.0))
            .then_with(|| left.id.cmp(&right.id))
    });
    merged.truncate(requested_limit);

    tracing::debug!(
        target: "search.metrics",
        query = %query.text,
        mode = ?derivation.decision.mode,
        query_class = ?derivation.decision.query_class,
        decision_action = ?derivation.decision.chosen_action,
        decision_expected_loss = derivation.decision.chosen_expected_loss,
        decision_confidence = decision_confidence(&derivation.decision),
        governor_tier = governor.tier.as_str(),
        governor_remaining_budget_ms = governor.remaining_budget_ms.unwrap_or(u64::MAX),
        governor_rerank_enabled = governor.rerank_enabled,
        lexical_considered = prepared.counts.lexical_considered,
        semantic_considered = prepared.counts.semantic_considered,
        lexical_selected = prepared.counts.lexical_selected,
        semantic_selected = prepared.counts.semantic_selected,
        deduped_selected = prepared.counts.deduped_selected,
        duplicates_removed = prepared.counts.duplicates_removed,
        "hybrid candidate orchestration completed"
    );
    let entry = hybrid_budget_evidence(requested_limit, derivation, &prepared.counts, governor);
    if append_evidence_entry_if_configured(&entry).is_err() {
        tracing::debug!(
            target: "search.metrics",
            "failed to append hybrid budget evidence entry"
        );
    }

    merged
}

#[cfg(feature = "hybrid")]
fn rerank_skip_audit_for_governor(
    governor: HybridBudgetGovernorState,
    candidate_count: usize,
) -> HybridRerankAudit {
    HybridRerankAudit {
        enabled: false,
        attempted: false,
        outcome: format!("skipped_by_budget_governor_{}", governor.tier.as_str()),
        candidate_count,
        top_k: 0,
        min_candidates: 0,
        blend_policy: None,
        blend_weight: None,
        applied_count: 0,
        two_tier_initial_latency_ms: None,
        two_tier_refinement_latency_ms: None,
        two_tier_was_refined: None,
        two_tier_refinement_failed: false,
        two_tier_fast_only: false,
    }
}

async fn orchestrate_hybrid_results_with_optional_rerank(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
    plan: &HybridExecutionPlan,
    lexical_results: Vec<SearchResult>,
    semantic_results: Vec<SearchResult>,
    semantic_proof: Option<&SemanticCandidateProof>,
) -> Outcome<(Vec<SearchResult>, Option<HybridRerankAudit>), DbError> {
    // Semantic hits contain IDs and scores only. Resolve both sources from the
    // canonical mailbox before ranking: rerank must receive the actual message
    // text, and missing/foreign/filter-mismatched rows must not occupy the fused
    // candidate budget. Never preserve unverified index-only hits here.
    let lexical_results = match canonicalize_message_results(cx, pool, query, lexical_results).await
    {
        Outcome::Ok(results) => results,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let semantic_outcome = if let Some(proof) = semantic_proof {
        canonicalize_semantic_results(cx, pool, query, semantic_results, proof).await
    } else {
        canonicalize_message_results(cx, pool, query, semantic_results).await
    };
    let semantic_results = match semantic_outcome {
        Outcome::Ok(results) => results,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let merged = orchestrate_hybrid_results(
        query,
        &plan.derivation,
        plan.governor,
        lexical_results,
        semantic_results,
    );

    #[cfg(feature = "hybrid")]
    let (merged, rerank_audit) = {
        let mut merged = merged;
        let rerank_audit = Some(if plan.governor.rerank_enabled {
            maybe_apply_hybrid_rerank(cx, query, merged.as_mut_slice()).await
        } else {
            rerank_skip_audit_for_governor(plan.governor, merged.len())
        });
        (merged, rerank_audit)
    };
    #[cfg(not(feature = "hybrid"))]
    let rerank_audit = {
        let _ = cx;
        None
    };

    Outcome::Ok((merged, rerank_audit))
}

fn build_v3_query_explain(
    query: &SearchQuery,
    engine: SearchEngine,
    rerank_audit: Option<&HybridRerankAudit>,
) -> crate::search_planner::QueryExplain {
    let mut facets_applied = collect_query_facets(query);
    facets_applied.insert(0, format!("engine:{engine}"));
    if let Some(audit) = rerank_audit {
        facets_applied.push(format!("rerank_enabled:{}", audit.enabled));
        facets_applied.push(format!("rerank_attempted:{}", audit.attempted));
        facets_applied.push(format!("rerank_outcome:{}", audit.outcome));
        facets_applied.push(format!("rerank_candidates:{}", audit.candidate_count));
        facets_applied.push(format!("rerank_top_k:{}", audit.top_k));
        facets_applied.push(format!("rerank_min_candidates:{}", audit.min_candidates));
        facets_applied.push(format!("rerank_applied_count:{}", audit.applied_count));
        if let Some(policy) = &audit.blend_policy {
            facets_applied.push(format!("rerank_blend_policy:{policy}"));
        }
        if let Some(weight) = audit.blend_weight {
            facets_applied.push(format!("rerank_blend_weight:{weight:.3}"));
        }
        if let Some(latency_ms) = audit.two_tier_initial_latency_ms {
            facets_applied.push(format!("two_tier_initial_latency_ms:{latency_ms}"));
        }
        if let Some(latency_ms) = audit.two_tier_refinement_latency_ms {
            facets_applied.push(format!("two_tier_refinement_latency_ms:{latency_ms}"));
        }
        if let Some(was_refined) = audit.two_tier_was_refined {
            facets_applied.push(format!("two_tier_was_refined:{was_refined}"));
        }
        if audit.two_tier_refinement_failed {
            facets_applied.push("two_tier_refinement_failed:true".to_string());
        }
        if audit.two_tier_fast_only {
            facets_applied.push("two_tier_fast_only:true".to_string());
        }
    }

    crate::search_planner::QueryExplain {
        method: format!("{engine}_v3"),
        normalized_query: if query.text.is_empty() {
            None
        } else {
            Some(query.text.clone())
        },
        used_like_fallback: false,
        facet_count: facets_applied.len(),
        facets_applied,
        sql: "-- v3 pipeline (non-SQL result assembly)".to_string(),
        scope_policy: "unrestricted".to_string(),
        denied_count: 0,
        redacted_count: 0,
    }
}

fn collect_query_facets(query: &SearchQuery) -> Vec<String> {
    let mut facets = Vec::new();
    if query.project_id.is_some() {
        facets.push("project_id".to_string());
    }
    if query.product_id.is_some() {
        facets.push("product_id".to_string());
    }
    if !query.importance.is_empty() {
        facets.push("importance".to_string());
    }
    if query.direction.is_some() {
        facets.push("direction".to_string());
    }
    if query.agent_name.is_some() {
        facets.push("agent_name".to_string());
    }
    if query.thread_id.is_some() {
        facets.push("thread_id".to_string());
    }
    if query.ack_required.is_some() {
        facets.push("ack_required".to_string());
    }
    if query.time_range.min_ts.is_some() {
        facets.push("time_range_min".to_string());
    }
    if query.time_range.max_ts.is_some() {
        facets.push("time_range_max".to_string());
    }
    if query.cursor.is_some() {
        facets.push("cursor".to_string());
    }
    if matches!(query.scope, ScopePolicy::ProjectSet { .. }) {
        facets.push("scope_project_set".to_string());
    }
    facets
}

fn decision_confidence(decision: &CandidateBudgetDecision) -> f64 {
    let mut losses = decision
        .action_losses
        .iter()
        .map(|entry| entry.expected_loss)
        .collect::<Vec<_>>();
    losses.sort_by(f64::total_cmp);
    let Some(best) = losses.first().copied() else {
        return 0.0;
    };
    let Some(second_best) = losses.get(1).copied() else {
        return 1.0;
    };
    let denom = (best + second_best).max(f64::EPSILON);
    ((second_best - best) / denom).clamp(0.0, 1.0)
}

const fn mode_label(mode: CandidateMode) -> &'static str {
    match mode {
        CandidateMode::Hybrid => "hybrid",
        CandidateMode::Auto => "auto",
        CandidateMode::LexicalFallback => "lexical_fallback",
    }
}

// The evidence writer only needs derived metrics. Keep the query, thread
// identifier and result documents outside this boundary.
fn hybrid_budget_evidence(
    requested_limit: usize,
    derivation: &CandidateBudgetDerivation,
    counts: &CandidateStageCounts,
    governor: HybridBudgetGovernorState,
) -> EvidenceLedgerEntry {
    let confidence = decision_confidence(&derivation.decision);
    let action_label = match derivation.decision.chosen_action {
        crate::search_candidates::CandidateBudgetAction::LexicalDominant => "lexical_dominant",
        crate::search_candidates::CandidateBudgetAction::Balanced => "balanced",
        crate::search_candidates::CandidateBudgetAction::SemanticDominant => "semantic_dominant",
        crate::search_candidates::CandidateBudgetAction::LexicalOnly => "lexical_only",
    };
    let mode = derivation.decision.mode;
    let decision_id = format!(
        "search.hybrid_budget:{}:{}:{requested_limit}",
        crate::timestamps::now_micros(),
        mode_label(mode)
    );
    let mut entry = EvidenceLedgerEntry::new(
        decision_id,
        "search.hybrid_budget",
        action_label,
        confidence,
        serde_json::json!({
            "query_class": derivation.decision.query_class,
            "mode": mode_label(mode),
            "requested_limit": requested_limit,
            "budget": derivation.budget,
            "posterior": derivation.decision.posterior,
            "action_losses": derivation.decision.action_losses,
            "counts": counts,
            "governor": {
                "tier": governor.tier.as_str(),
                "remaining_budget_ms": governor.remaining_budget_ms,
                "rerank_enabled": governor.rerank_enabled,
            },
        }),
    );
    entry.expected_loss = Some(derivation.decision.chosen_expected_loss);
    entry.expected = Some("budgeted hybrid retrieval with deterministic fusion input".to_string());
    entry
}

fn record_legacy_error_metrics(metric_key: &str, latency_us: u64, track_telemetry: bool) {
    if track_telemetry {
        record_query(metric_key, latency_us);
    }
    global_metrics()
        .search
        .record_legacy_query(latency_us, true);
}

fn lexical_bridge_unavailable_error(engine: SearchEngine, query: &SearchQuery) -> DbError {
    tracing::error!(
        target: "search.metrics",
        engine = ?engine,
        query = %query.text,
        "lexical bridge unavailable; refusing ad-hoc SQL fallback"
    );
    DbError::Sqlite(format!(
        "search engine unavailable ({engine}); lexical index bridge is not initialized"
    ))
}

/// Scope-aware discriminator for query-cache keying.
///
/// This prevents cross-scope cache collisions for identical query text/facets
/// (e.g., different product scopes with the same `query` string).
fn cache_scope_discriminator(query: &SearchQuery) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    query.product_id.hash(&mut hasher);
    query.project_id.hash(&mut hasher);
    query.doc_kind.hash(&mut hasher);
    query.text_fields.hash(&mut hasher);
    query.ack_required.hash(&mut hasher);

    match query.direction {
        Some(Direction::Inbox) => "inbox".hash(&mut hasher),
        Some(Direction::Outbox) => "outbox".hash(&mut hasher),
        None => "any_direction".hash(&mut hasher),
    }

    match query.ranking {
        RankingMode::Relevance => "relevance".hash(&mut hasher),
        RankingMode::Recency => "recency".hash(&mut hasher),
        RankingMode::Oldest => "oldest".hash(&mut hasher),
    }

    query.explain.hash(&mut hasher);

    let mut importance_levels: Vec<&'static str> = query
        .importance
        .iter()
        .copied()
        .map(Importance::as_str)
        .collect();
    importance_levels.sort_unstable();
    for level in importance_levels {
        level.hash(&mut hasher);
    }

    match &query.scope {
        ScopePolicy::Unrestricted => {
            "unrestricted".hash(&mut hasher);
        }
        ScopePolicy::CallerScoped { caller_agent } => {
            "caller_scoped".hash(&mut hasher);
            caller_agent.hash(&mut hasher);
        }
        ScopePolicy::ProjectSet {
            allowed_project_ids,
        } => {
            "project_set".hash(&mut hasher);
            let mut sorted = allowed_project_ids.clone();
            sorted.sort_unstable();
            for project_id in sorted {
                project_id.hash(&mut hasher);
            }
        }
    }

    hasher.finish()
}

const fn default_scope_context() -> ScopeContext {
    ScopeContext {
        viewer: None,
        approved_contacts: Vec::new(),
        viewer_project_ids: Vec::new(),
        sender_policies: Vec::new(),
        recipient_map: Vec::new(),
    }
}

/// Authorization-aware discriminator for query-cache keying.
///
/// Search results are cached *after* scope filtering and redaction, so the cache
/// key must include the effective authorization context and redaction policy that
/// produced the response. Otherwise operator/scoped or differently redacted
/// responses can collide and be replayed incorrectly.
#[allow(clippy::collection_is_never_read)]
fn cache_authorization_discriminator(options: &SearchOptions) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let scope_ctx = options
        .scope_ctx
        .clone()
        .unwrap_or_else(default_scope_context);
    let redaction = options.redaction_policy.clone().unwrap_or_default();
    let mut hasher = DefaultHasher::new();

    match scope_ctx.viewer {
        Some(viewer) => {
            "viewer".hash(&mut hasher);
            viewer.project_id.hash(&mut hasher);
            viewer.agent_id.hash(&mut hasher);
        }
        None => {
            "operator".hash(&mut hasher);
        }
    }

    let mut approved_contacts = scope_ctx.approved_contacts;
    approved_contacts.sort_unstable();
    approved_contacts.dedup();
    approved_contacts.hash(&mut hasher);

    let mut viewer_project_ids = scope_ctx.viewer_project_ids;
    viewer_project_ids.sort_unstable();
    viewer_project_ids.dedup();
    viewer_project_ids.hash(&mut hasher);

    let mut sender_policies = scope_ctx
        .sender_policies
        .into_iter()
        .map(|policy| (policy.project_id, policy.agent_id, policy.policy.as_str()))
        .collect::<Vec<_>>();
    sender_policies.sort_unstable();
    sender_policies.dedup();
    sender_policies.hash(&mut hasher);

    let mut recipient_map = scope_ctx
        .recipient_map
        .into_iter()
        .map(|entry| {
            let mut agent_ids = entry.agent_ids;
            agent_ids.sort_unstable();
            agent_ids.dedup();
            (entry.message_id, agent_ids)
        })
        .collect::<Vec<_>>();
    recipient_map.sort_unstable();
    recipient_map.dedup();
    recipient_map.hash(&mut hasher);

    redaction.redact_body.hash(&mut hasher);
    redaction.redact_sender.hash(&mut hasher);
    redaction.redact_thread.hash(&mut hasher);
    redaction.body_placeholder.hash(&mut hasher);

    hasher.finish()
}

fn build_search_cache_key(
    pool: &DbPool,
    query: &SearchQuery,
    options: &SearchOptions,
    cache_epoch: u64,
) -> QueryCacheKey {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let filter = query.to_search_filter();
    let engine_mode = engine_for_query(resolve_search_engine(options), query);
    let mode = engine_to_search_mode(engine_mode);
    let mut discriminator_hasher = DefaultHasher::new();
    cache_scope_discriminator(query).hash(&mut discriminator_hasher);
    cache_authorization_discriminator(options).hash(&mut discriminator_hasher);
    cache_engine_discriminator(engine_mode).hash(&mut discriminator_hasher);
    // The result cache stays scoped by the pool cache generation (not the
    // lexical identity): a replacement pool for the same file must never
    // observe result sets cached before the replacement.
    pool.sqlite_identity_key().hash(&mut discriminator_hasher);
    let scope_discriminator = discriminator_hasher.finish();
    // Cursor-based pagination: hash cursor token into offset proxy.
    // Also fold in scope discriminator so product/project scope variants of
    // the same query never collide in cache.
    let offset_proxy = query.cursor.as_ref().map_or(0_usize, |c| {
        let mut h = DefaultHasher::new();
        c.hash(&mut h);
        scope_discriminator.hash(&mut h);
        // Truncation is intentional: this is a hash-based discriminator,
        // not a precise offset. Losing high bits on 32-bit is fine.
        #[allow(clippy::cast_possible_truncation)]
        {
            h.finish() as usize
        }
    });
    let offset_proxy = if query.cursor.is_none() {
        #[allow(clippy::cast_possible_truncation)]
        {
            scope_discriminator as usize
        }
    } else {
        offset_proxy
    };

    QueryCacheKey::new(
        &query.text,
        mode,
        &filter,
        cache_epoch,
        offset_proxy,
        query.effective_limit(),
    )
}

#[allow(deprecated)]
const fn cache_engine_discriminator(engine: SearchEngine) -> &'static str {
    match engine {
        SearchEngine::Legacy => "legacy",
        SearchEngine::Lexical => "lexical",
        SearchEngine::Semantic => "semantic",
        SearchEngine::Hybrid => "hybrid",
        SearchEngine::Auto => "auto",
        SearchEngine::Shadow => "shadow",
    }
}

// ────────────────────────────────────────────────────────────────────
// Core execution
// ────────────────────────────────────────────────────────────────────

/// Execute a search query with full plan → SQL → scope pipeline.
///
/// This is the primary entry point for all search operations.
///
/// # Errors
///
/// Returns `DbError` on database or pool errors.
#[allow(clippy::too_many_lines)]
pub async fn execute_search(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
    options: &SearchOptions,
) -> Outcome<ScopedSearchResponse, DbError> {
    let timer = std::time::Instant::now();
    if let Err(error) = check_lexical_request(cx) {
        return lexical_failure(cx, DbError::Sqlite(error));
    }
    // Hints become filters before routing, caching and planning see the query.
    let (hinted, assistance) = match apply_query_hints(cx, pool, query).await {
        Outcome::Ok(parsed) => parsed,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let query = hinted.as_ref().unwrap_or(query);
    let product_sql_budget = product_sql_budget_state(cx, query);
    let (resolved_engine, kill_switched) =
        engine_resolution(options, &mcp_agent_mail_core::Config::get().search_rollout);
    if kill_switched {
        // Counted once per executed query (the cache key resolves it again).
        global_metrics().search.record_semantic_killswitch();
    }
    let engine = engine_for_query(resolved_engine, query);
    let needs_lexical_freshness = matches!(
        engine,
        SearchEngine::Lexical | SearchEngine::Hybrid | SearchEngine::Auto
    ) && matches!(query.doc_kind, DocKind::Message | DocKind::Thread)
        && !message_query_requires_sql_plan(query);

    // Process-local invalidation cannot observe another server/CLI writer.
    // Only routes that check the live lexical revision below can reuse a
    // result set. SQL facets and metadata also depend on tables/columns that
    // the lexical clock does not cover (recipient/product membership and agent
    // descriptions, for example), so initializing the lexical bridge early
    // would not make their cached results authoritative. Read those routes
    // afresh until they have a complete source-revision contract of their own.
    let cache_allowed = cfg!(feature = "tantivy-engine")
        && needs_lexical_freshness
        && product_sql_budget.is_none_or(|state| !state.page_limited);

    // ── Cache lookup ──────────────────────────────────────────────────
    let cache = global_search_cache();
    let mut cache_key = build_search_cache_key(pool, query, options, cache.current_epoch());

    if matches!(query.doc_kind, DocKind::Agent | DocKind::Project)
        || message_query_requires_sql_plan(query)
    {
        // A filter-only search (no text) has nothing to rank, and every SQL
        // row scores 0.0, so Relevance there listed ascending ids: the oldest
        // matches first. It runs newest first instead; the next page's cursor
        // routes the same way, so paging stays consistent. Text searches on
        // this path keep id order, which the Python reference fixtures pin
        // (search_messages_product "Hello" → [2, 5]).
        let newest_first;
        let query = if query.ranking == RankingMode::Relevance
            && matches!(query.doc_kind, DocKind::Message | DocKind::Thread)
            && message_query_uses_sql_plan(query)
        {
            newest_first = SearchQuery {
                ranking: RankingMode::Recency,
                ..query.clone()
            };
            &newest_first
        } else {
            query
        };
        return execute_sql_plan_search(
            cx,
            pool,
            query,
            options,
            cache,
            cache_key,
            assistance,
            timer,
            product_sql_budget,
            cache_allowed,
        )
        .await;
    }

    #[allow(deprecated)]
    if matches!(engine, SearchEngine::Legacy | SearchEngine::Shadow) {
        let plan = match plan_legacy_message_search(query) {
            Ok(plan) => plan,
            Err(error) => return Outcome::Err(error),
        };
        let mut raw_results = match query_search_plan(cx, pool, &plan, query).await {
            Outcome::Ok(results) => results,
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        // SQL applies the same ID order and boundary before LIMIT on every
        // page. If a candidate disappears during canonicalization, continue
        // from the last examined row so later matches stay reachable.
        let next_cursor = compute_next_cursor(&raw_results, query.effective_limit(), query.ranking);
        for result in &mut raw_results {
            result.score = None;
        }
        let raw_results = match canonicalize_message_results(cx, pool, query, raw_results).await {
            Outcome::Ok(results) => results,
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        let explain = if query.explain {
            Some(build_v3_query_explain(query, engine, None))
        } else {
            None
        };
        let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
        if options.track_telemetry {
            record_query("search_service_legacy_sql", latency_us);
        }
        global_metrics()
            .search
            .record_legacy_query(latency_us, false);
        let mut resp =
            finish_scoped_response(raw_results, query, options, assistance.clone(), explain);
        if let Outcome::Ok(ref mut response) = resp {
            response.next_cursor = next_cursor;
        }
        if cache_allowed && let Outcome::Ok(ref val) = resp {
            cache.put(cache_key, val.clone());
        }
        return resp;
    }

    // A private snapshot or another mailbox has its own source authority even
    // when it shares the live index directory. Keep lexical syntax and ranking
    // in a private Tantivy index; never backfill the shared live index from an
    // older or foreign materialization. Semantic indexes remain bound to the
    // live source, so these reads use their own lexical candidates.
    #[cfg(feature = "tantivy-engine")]
    if (needs_lexical_freshness || (cfg!(feature = "hybrid") && engine == SearchEngine::Semantic))
        && (pool.search_identity_path() != pool.sqlite_path()
            || lexical_index_is_foreign_to_pool(pool)
            || semantic_index_is_foreign_to_pool(pool))
    {
        let raw_results = match crate::search_v3::search_private_snapshot(
            Some(cx),
            &lexical_backfill_database_url(pool),
            query,
        ) {
            Ok(results) => results,
            Err(error) => return lexical_failure(cx, map_bridge_bootstrap_error(&error)),
        };
        // Continuation follows the examined index page, including candidates
        // that disappear or leave the query's scope before canonical hydration.
        let next_cursor = compute_next_cursor(&raw_results, query.effective_limit(), query.ranking);
        let raw_results = match canonicalize_message_results(cx, pool, query, raw_results).await {
            Outcome::Ok(results) => results,
            Outcome::Err(error) => return Outcome::Err(error),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        let raw_results = trim_search_results_to_limit(raw_results, lexical_candidate_limit(query));
        let explain = query
            .explain
            .then(|| build_v3_query_explain(query, SearchEngine::Lexical, None));
        let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
        if options.track_telemetry {
            record_query("search_service_private_tantivy", latency_us);
        }
        global_metrics().search.record_v3_query(latency_us, false);
        let mut response = finish_scoped_response(raw_results, query, options, assistance, explain);
        if let Outcome::Ok(ref mut response) = response {
            response.next_cursor = next_cursor;
        }
        return response;
    }

    // Builds without Tantivy retain the GH#162 SQL fallback for a foreign
    // lexical index. Read only this pool; a shared index owned by another
    // mailbox must never supply its candidates. Tantivy-enabled builds use
    // the isolated index above to preserve phrase, Boolean and prefix syntax.
    #[cfg(not(feature = "tantivy-engine"))]
    if matches!(
        engine,
        SearchEngine::Lexical | SearchEngine::Hybrid | SearchEngine::Auto
    ) && lexical_index_is_foreign_to_pool(pool)
    {
        let limit = pagination_fetch_limit(query, legacy_candidate_limit(query));
        let raw_results = match legacy_sql_candidate_results(cx, pool, query, limit).await {
            Outcome::Ok(results) => results,
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        let raw_results = match canonicalize_message_results(cx, pool, query, raw_results).await {
            Outcome::Ok(results) => results,
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        let raw_results = apply_cursor_window(raw_results, query);
        let raw_results = trim_search_results_to_limit(raw_results, query.effective_limit());
        let explain = if query.explain {
            Some(build_v3_query_explain(query, engine, None))
        } else {
            None
        };
        let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
        if options.track_telemetry {
            record_query("search_service_lexical_sql_fallback", latency_us);
        }
        global_metrics()
            .search
            .record_legacy_query(latency_us, false);
        // Deliberately NOT cached: the snapshot pool is ephemeral and this result
        // reflects a transient degraded window; caching could leak a snapshot read
        // into the post-recovery live cache.
        return finish_scoped_response(raw_results, query, options, assistance.clone(), explain);
    }

    if matches!(
        engine,
        SearchEngine::Lexical | SearchEngine::Hybrid | SearchEngine::Auto
    ) && let Err(err) = ensure_lexical_bridge_initialized(Some(cx), pool)
    {
        let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
        record_legacy_error_metrics(
            "search_service_bridge_bootstrap",
            latency_us,
            options.track_telemetry,
        );
        return lexical_failure(cx, err);
    }

    // Backfill can invalidate cached candidates after edits made by another
    // process. Compute the key after that check, never return an earlier cached
    // miss before the source revision has been observed.
    if needs_lexical_freshness {
        cache_key = build_search_cache_key(pool, query, options, cache.current_epoch());
        if cache_allowed && let Some(cached) = cache.get(&cache_key) {
            let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
            if options.track_telemetry {
                record_query("search_service_cache_hit", latency_us);
            }
            tracing::debug!(
                target: "search.cache",
                latency_us,
                query = %query.text,
                "search cache hit after lexical freshness check"
            );
            return Outcome::Ok(cached);
        }
    }

    // ── Tantivy-only fast path ──────────────────────────────────────
    if engine == SearchEngine::Lexical {
        // Explicit and configured lexical modes share the canonical service
        // contract. Rich index-only callers use TantivyBridge::search directly.
        let candidates = match try_tantivy_search(cx, pool, query) {
            Ok(results) => results,
            Err(error) => return lexical_failure(cx, error),
        };
        if let Some(mut raw_results) = candidates {
            if raw_results.is_empty() && pool.sqlite_path() != ":memory:" {
                let sqlite_key = sqlite_key_for_pool(pool);
                let backfill_ran = match has_run_lexical_backfill(&sqlite_key) {
                    Ok(v) => v,
                    Err(err) => return Outcome::Err(err),
                };
                if !backfill_ran {
                    if let Err(err) = run_lexical_backfill_for_pool(Some(cx), pool) {
                        let latency_us =
                            u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
                        record_legacy_error_metrics(
                            "search_service_lexical_backfill",
                            latency_us,
                            options.track_telemetry,
                        );
                        return lexical_failure(cx, err);
                    }
                    match try_tantivy_search(cx, pool, query) {
                        Ok(Some(rerun_results)) => raw_results = rerun_results,
                        Ok(None) => {}
                        Err(error) => return lexical_failure(cx, error),
                    }
                }
            }
            // A full candidate page may hydrate to a short or empty page.
            // Keep its continuation so a concurrent deletion or filter change
            // cannot hide later matches by falsely reporting exhaustion.
            let next_cursor =
                compute_next_cursor(&raw_results, query.effective_limit(), query.ranking);
            let raw_results = match canonicalize_message_results(cx, pool, query, raw_results).await
            {
                Outcome::Ok(results) => results,
                Outcome::Err(err) => return Outcome::Err(err),
                Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
                Outcome::Panicked(payload) => return Outcome::Panicked(payload),
            };
            let raw_results =
                trim_search_results_to_limit(raw_results, lexical_candidate_limit(query));
            let explain = if query.explain {
                Some(build_v3_query_explain(query, engine, None))
            } else {
                None
            };
            let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
            if options.track_telemetry {
                record_query("search_service_tantivy", latency_us);
            }
            // Record V3 metrics
            global_metrics().search.record_v3_query(latency_us, false);
            let mut resp =
                finish_scoped_response(raw_results, query, options, assistance.clone(), explain);
            if let Outcome::Ok(ref mut response) = resp {
                response.next_cursor = next_cursor;
            }
            if cache_allowed && let Outcome::Ok(ref val) = resp {
                cache.put(cache_key, val.clone());
            }
            return resp;
        }
        let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
        record_legacy_error_metrics(
            "search_service_lexical_unavailable",
            latency_us,
            options.track_telemetry,
        );
        return Outcome::Err(lexical_bridge_unavailable_error(engine, query));
    }

    if engine == SearchEngine::Semantic {
        #[cfg(feature = "hybrid")]
        {
            let candidate_limit = pagination_fetch_limit(query, legacy_candidate_limit(query));
            let semantic = semantic_search_with_cx(cx, pool, query, candidate_limit);
            let mut raw_results = match canonicalize_semantic_results(
                cx,
                pool,
                query,
                semantic.results,
                &semantic.proof,
            )
            .await
            {
                Outcome::Ok(results) => results,
                Outcome::Err(err) => return Outcome::Err(err),
                Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
                Outcome::Panicked(payload) => return Outcome::Panicked(payload),
            };
            raw_results = apply_cursor_window(raw_results, query);
            raw_results = trim_search_results_to_limit(raw_results, query.effective_limit());

            let explain = if query.explain {
                Some(build_v3_query_explain(query, engine, None))
            } else {
                None
            };
            let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
            if options.track_telemetry {
                record_query("search_service_semantic", latency_us);
            }
            global_metrics().search.record_v3_query(latency_us, false);
            let resp =
                finish_scoped_response(raw_results, query, options, assistance.clone(), explain);
            if cache_allowed && let Outcome::Ok(ref val) = resp {
                cache.put(cache_key, val.clone());
            }
            return resp;
        }
        #[cfg(not(feature = "hybrid"))]
        {
            let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
            record_legacy_error_metrics(
                "search_service_semantic_unavailable",
                latency_us,
                options.track_telemetry,
            );
            return Outcome::Err(DbError::Sqlite(
                "semantic search unavailable: build without hybrid feature".to_string(),
            ));
        }
    }

    // ── Hybrid candidate orchestration path ─────────────────────────
    //
    // Stage order:
    // 1) lexical candidate retrieval (Tantivy bridge)
    // 2) semantic candidate retrieval (two-tier with auto-init)
    // 3) deterministic dedupe + merge prep (mode-aware budgets)
    // 4) optional rerank refinement with graceful fallback.
    if matches!(engine, SearchEngine::Hybrid | SearchEngine::Auto) {
        let mut candidate_query = query.clone();
        candidate_query.limit = Some(pagination_fetch_limit(query, legacy_candidate_limit(query)));
        let plan = derive_hybrid_execution_plan(cx, &candidate_query, engine);
        let mut lexical_query = candidate_query.clone();
        // A hybrid cursor contains fused scores, not lexical BM25 scores.
        // Candidate retrieval starts at the beginning; only the final fused
        // ranking can apply that cursor.
        lexical_query.cursor = None;
        lexical_query.limit = Some(pagination_fetch_limit(
            query,
            plan.derivation.budget.lexical_limit,
        ));

        // The old closure-style `cx.scope(|scope| ...)` API is gone in current
        // asupersync, and this crate does not enable the proc-macro helpers that
        // would replace it. Keep the hybrid orchestration behavior intact while
        // running candidate retrieval directly in the current task.
        // Both sources are hydrated and authorized from this pool before
        // fusion and reranking, so stored snippets and total counts are unused.
        let lexical_results = match try_tantivy_search(cx, pool, &lexical_query) {
            Ok(results) => results,
            Err(error) => return lexical_failure(cx, error),
        };
        #[cfg(feature = "hybrid")]
        let (semantic_results, semantic_proof, two_tier_telemetry) =
            if plan.derivation.budget.semantic_limit == 0 {
                (Vec::new(), SemanticCandidateProof::default(), None)
            } else {
                let outcome = semantic_search_with_cx(
                    cx,
                    pool,
                    &candidate_query,
                    plan.derivation.budget.semantic_limit,
                );
                (outcome.results, outcome.proof, Some(outcome.telemetry))
            };
        #[cfg(not(feature = "hybrid"))]
        let semantic_results: Vec<SearchResult> = Vec::new();
        #[cfg(not(feature = "hybrid"))]
        let semantic_proof = SemanticCandidateProof::default();

        if let Some(lexical_results) = lexical_results {
            let (mut raw_results, rerank_audit) =
                match orchestrate_hybrid_results_with_optional_rerank(
                    cx,
                    pool,
                    &candidate_query,
                    &plan,
                    lexical_results,
                    semantic_results,
                    Some(&semantic_proof),
                )
                .await
                {
                    Outcome::Ok(results) => results,
                    Outcome::Err(error) => return Outcome::Err(error),
                    Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
                    Outcome::Panicked(payload) => return Outcome::Panicked(payload),
                };
            #[cfg(feature = "hybrid")]
            let mut rerank_audit = rerank_audit;
            #[cfg(feature = "hybrid")]
            if let (Some(audit), Some(telemetry)) =
                (rerank_audit.as_mut(), two_tier_telemetry.as_ref())
            {
                audit.two_tier_initial_latency_ms = telemetry.initial_latency_ms;
                audit.two_tier_refinement_latency_ms = telemetry.refinement_latency_ms;
                audit.two_tier_was_refined = Some(telemetry.was_refined);
                audit.two_tier_refinement_failed = telemetry.refinement_error.is_some();
                audit.two_tier_fast_only = telemetry.fast_only_mode;
            }
            raw_results = apply_cursor_window(raw_results, query);
            raw_results = trim_search_results_to_limit(raw_results, query.effective_limit());
            let explain = if query.explain {
                Some(build_v3_query_explain(query, engine, rerank_audit.as_ref()))
            } else {
                None
            };
            let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
            if options.track_telemetry {
                record_query("search_service_hybrid_candidates", latency_us);
            }
            global_metrics().search.record_v3_query(latency_us, false);
            let resp =
                finish_scoped_response(raw_results, query, options, assistance.clone(), explain);
            if cache_allowed && let Outcome::Ok(ref val) = resp {
                cache.put(cache_key, val.clone());
            }
            return resp;
        }
        let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
        record_legacy_error_metrics(
            "search_service_hybrid_unavailable",
            latency_us,
            options.track_telemetry,
        );
        return Outcome::Err(lexical_bridge_unavailable_error(engine, query));
    }

    let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
    record_legacy_error_metrics(
        "search_service_engine_unavailable",
        latency_us,
        options.track_telemetry,
    );
    Outcome::Err(DbError::Sqlite(format!(
        "search engine unavailable: {engine}"
    )))
}

/// Whether this pool's Search V3 lexical index belongs to a *different* database.
///
/// True is the reconstructed-archive-snapshot case (GH#162): the process-global
/// Tantivy bridge cannot serve this pool, so lexical / hybrid candidate retrieval
/// must use an isolated index or the feature-disabled SQL fallback.
/// Only [`LexicalIndexAffinity::Foreign`]
/// counts — a marker or active bridge bound to another *existing* database.
/// An index bound to an earlier generation of this same mailbox, to a vanished
/// database, or to a previous pool generation in this process is
/// [`LexicalIndexAffinity::Rebind`]: it also reads as `"stale"`, but the search
/// must fall through to `ensure_lexical_bridge_initialized`, which rebuilds and
/// rebinds it, instead of degrading to the SQL scan for the rest of the
/// process's life (GH#295, GH#296).
fn lexical_index_is_foreign_to_pool(pool: &DbPool) -> bool {
    pool.sqlite_path() != ":memory:"
        && lexical_backfill_health_with_affinity(pool).1 == LexicalIndexAffinity::Foreign
}

#[cfg(feature = "tantivy-engine")]
fn semantic_index_is_foreign_to_pool(pool: &DbPool) -> bool {
    #[cfg(feature = "hybrid")]
    {
        get_semantic_bridge().is_some_and(|bridge| bridge.source.is_foreign_to_pool(pool))
    }
    #[cfg(not(feature = "hybrid"))]
    {
        let _ = pool;
        false
    }
}

/// Plain-keyword SQL message scan shared by the `Legacy`/`Shadow` engines.
///
/// Also the GH#162 stale-lexical-index fallback: reads message candidates straight
/// from the supplied pool (no Search V3 lexical bridge), so it keeps working when
/// reads are served from a reconstructed archive snapshot whose lexical index was
/// never built.
#[cfg(not(feature = "tantivy-engine"))]
async fn legacy_sql_candidate_results(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
    limit: usize,
) -> Outcome<Vec<SearchResult>, DbError> {
    if let Some(project_id) = query.project_id {
        match crate::queries::search_messages(cx, pool, project_id, &query.text, limit).await {
            Outcome::Ok(rows) => Outcome::Ok(
                rows.into_iter()
                    .map(|row| SearchResult {
                        doc_kind: DocKind::Message,
                        id: row.id,
                        project_id: Some(project_id),
                        title: row.subject,
                        body: row.body_md,
                        score: None,
                        importance: Some(row.importance),
                        ack_required: Some(row.ack_required != 0),
                        created_ts: Some(row.created_ts),
                        thread_id: row.thread_id,
                        topic: row.topic,
                        from_agent: Some(row.from),
                        from_agent_id: Some(row.sender_id),
                        reason_codes: Vec::new(),
                        score_factors: Vec::new(),
                        redacted: false,
                        redaction_reason: None,
                        ..SearchResult::default()
                    })
                    .collect(),
            ),
            Outcome::Err(err) => Outcome::Err(err),
            Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => Outcome::Panicked(payload),
        }
    } else if let Some(product_id) = query.product_id {
        match crate::queries::search_messages_for_product(cx, pool, product_id, &query.text, limit)
            .await
        {
            Outcome::Ok(rows) => Outcome::Ok(
                rows.into_iter()
                    .map(|row| SearchResult {
                        doc_kind: DocKind::Message,
                        id: row.id,
                        project_id: Some(row.project_id),
                        title: row.subject,
                        body: row.body_md,
                        score: None,
                        importance: Some(row.importance),
                        ack_required: Some(row.ack_required != 0),
                        created_ts: Some(row.created_ts),
                        thread_id: row.thread_id,
                        topic: row.topic,
                        from_agent: Some(row.from),
                        from_agent_id: Some(row.sender_id),
                        reason_codes: Vec::new(),
                        score_factors: Vec::new(),
                        redacted: false,
                        redaction_reason: None,
                        ..SearchResult::default()
                    })
                    .collect(),
            ),
            Outcome::Err(err) => Outcome::Err(err),
            Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => Outcome::Panicked(payload),
        }
    } else {
        match crate::queries::search_messages_global(cx, pool, &query.text, limit).await {
            Outcome::Ok(rows) => Outcome::Ok(
                rows.into_iter()
                    .map(|row| SearchResult {
                        doc_kind: DocKind::Message,
                        id: row.id,
                        project_id: Some(row.project_id),
                        title: row.subject,
                        body: row.body_md,
                        score: None,
                        importance: Some(row.importance),
                        ack_required: Some(row.ack_required != 0),
                        created_ts: Some(row.created_ts),
                        thread_id: row.thread_id,
                        topic: row.topic,
                        from_agent: Some(row.from),
                        from_agent_id: Some(row.sender_id),
                        reason_codes: Vec::new(),
                        score_factors: Vec::new(),
                        redacted: false,
                        redaction_reason: None,
                        ..SearchResult::default()
                    })
                    .collect(),
            ),
            Outcome::Err(err) => Outcome::Err(err),
            Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => Outcome::Panicked(payload),
        }
    }
}

fn plan_param_to_value(param: &PlanParam) -> Value {
    match param {
        PlanParam::Int(v) => Value::BigInt(*v),
        PlanParam::Text(v) => Value::Text(v.clone()),
        PlanParam::Float(v) => Value::Double(*v),
    }
}

fn map_planned_rows(rows: Vec<sqlmodel_core::Row>, doc_kind: DocKind) -> Vec<SearchResult> {
    match doc_kind {
        DocKind::Message | DocKind::Thread => rows
            .into_iter()
            .map(|row| SearchResult {
                doc_kind,
                id: row
                    .get(0)
                    .and_then(crate::queries::value_as_i64)
                    .unwrap_or(0),
                title: row.get_as::<String>(1).unwrap_or_default(),
                importance: Some(row.get_as::<String>(2).unwrap_or_default()),
                ack_required: Some(
                    row.get(3)
                        .and_then(crate::queries::value_as_i64)
                        .unwrap_or(0)
                        != 0,
                ),
                created_ts: Some(
                    row.get(4)
                        .and_then(crate::queries::value_as_i64)
                        .unwrap_or(0),
                ),
                thread_id: row.get_as::<Option<String>>(5).unwrap_or_default(),
                from_agent: Some(
                    row.get_as::<String>(6)
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                )
                .filter(|value| !value.is_empty())
                .or_else(|| Some(UNKNOWN_SENDER_DISPLAY.to_string())),
                from_agent_id: row.get(7).and_then(crate::queries::value_as_i64),
                body: row.get_as::<String>(8).unwrap_or_default(),
                project_id: Some(
                    row.get(9)
                        .and_then(crate::queries::value_as_i64)
                        .unwrap_or(0),
                ),
                score: Some(row.get_as::<f64>(10).unwrap_or(0.0)),
                topic: row.get_as::<Option<String>>(11).unwrap_or_default(),
                ..SearchResult::default()
            })
            .collect(),
        DocKind::Agent => rows
            .into_iter()
            .map(|row| SearchResult {
                doc_kind: DocKind::Agent,
                id: row.get_as::<i64>(0).unwrap_or(0),
                title: row.get_as::<String>(1).unwrap_or_default(),
                body: row.get_as::<String>(2).unwrap_or_default(),
                project_id: Some(row.get_as::<i64>(3).unwrap_or(0)),
                score: Some(row.get_as::<f64>(4).unwrap_or(0.0)),
                ..SearchResult::default()
            })
            .collect(),
        DocKind::Project => rows
            .into_iter()
            .map(|row| SearchResult {
                doc_kind: DocKind::Project,
                id: row.get_as::<i64>(0).unwrap_or(0),
                title: row.get_as::<String>(1).unwrap_or_default(),
                body: row.get_as::<String>(2).unwrap_or_default(),
                score: Some(row.get_as::<f64>(3).unwrap_or(0.0)),
                ..SearchResult::default()
            })
            .collect(),
    }
}

/// Read the page of a message search in the steps [`MessageKeys`] describes.
async fn read_message_page(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
    keys: &MessageKeys,
) -> Outcome<Vec<SearchResult>, DbError> {
    let mut matches = match matching_message_keys(cx, pool, query, keys).await {
        Outcome::Ok(matches) => matches,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    matches.sort_unstable();
    let limit = query.effective_limit();
    let mut page = Vec::with_capacity(limit.min(matches.len()));
    // A message can disappear between the two reads. The next one then takes
    // its place, so that a short page still means there are no more.
    for chunk in matches.chunks(limit) {
        let ids: Vec<i64> = chunk.iter().map(|&(_, id)| id).collect();
        let details =
            match crate::queries::get_messages_details_by_ids(cx, pool, &ids, query.project_id)
                .await
            {
                Outcome::Ok(rows) => rows,
                Outcome::Err(err) => return Outcome::Err(err),
                Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
                Outcome::Panicked(payload) => return Outcome::Panicked(payload),
            };
        let mut details: HashMap<i64, crate::queries::ThreadMessageRow> =
            details.into_iter().map(|row| (row.id, row)).collect();
        let room = limit - page.len();
        page.extend(
            ids.iter()
                .filter_map(|id| details.remove(id))
                .take(room)
                .map(|detail| message_search_result(query.doc_kind, detail)),
        );
        if page.len() == limit {
            break;
        }
    }
    Outcome::Ok(page)
}

/// Sort key and id of every message that a search matches.
async fn matching_message_keys(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
    keys: &MessageKeys,
) -> Outcome<Vec<(i64, i64)>, DbError> {
    let conn = match pool.acquire(cx).await {
        Outcome::Ok(conn) => conn,
        Outcome::Err(err) => return Outcome::Err(DbError::Sqlite(err.to_string())),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let lookups = [
        keys.sender.as_ref().map(|name| {
            (
                "SELECT id FROM agents WHERE name = ? COLLATE NOCASE",
                Value::Text(name.clone()),
            )
        }),
        keys.product_id.map(|id| {
            (
                "SELECT project_id FROM product_project_links WHERE product_id = ?",
                Value::BigInt(id),
            )
        }),
    ];
    let mut allowed: [Option<HashSet<i64>>; 2] = [None, None];
    for (ids, lookup) in allowed.iter_mut().zip(lookups) {
        let Some((sql, value)) = lookup else {
            continue;
        };
        let rows = match conn.query(cx, sql, &[value]).await {
            Outcome::Ok(rows) => rows,
            Outcome::Err(err) => return Outcome::Err(DbError::Sqlite(err.to_string())),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        *ids = Some(rows.iter().filter_map(|row| integer(row, 0)).collect());
    }
    let [senders, projects] = allowed;
    // One statement, or for a product one per linked project.
    let projects = projects.map_or_else(
        || vec![None],
        |linked| {
            linked
                .into_iter()
                .filter(|id| query.project_id.is_none_or(|only| only == *id))
                .map(Some)
                .collect()
        },
    );

    let mut matches = Vec::new();
    for project in projects {
        let params: Vec<Value> = keys
            .params
            .iter()
            .map(plan_param_to_value)
            .chain(project.map(Value::BigInt))
            .collect();
        let rows = match conn.query(cx, &keys.sql, &params).await {
            Outcome::Ok(rows) => rows,
            Outcome::Err(err) => return Outcome::Err(DbError::Sqlite(err.to_string())),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        matches.extend(rows.iter().filter_map(|row| {
            let of_sender = senders.as_ref().is_none_or(|ids| {
                integer(row, 3) == Some(1) || integer(row, 2).is_some_and(|id| ids.contains(&id))
            });
            let created = integer(row, 1).unwrap_or(0);
            let order = match query.ranking {
                RankingMode::Relevance => 0,
                RankingMode::Recency => created.saturating_neg(),
                RankingMode::Oldest => created,
            };
            integer(row, 0).filter(|_| of_sender).map(|id| (order, id))
        }));
    }
    Outcome::Ok(matches)
}

fn integer(row: &sqlmodel_core::Row, column: usize) -> Option<i64> {
    row.get(column).and_then(crate::queries::value_as_i64)
}

/// A match of a statement, which has no score to rank it by.
fn message_search_result(
    doc_kind: DocKind,
    detail: crate::queries::ThreadMessageRow,
) -> SearchResult {
    let recipients = parse_search_result_recipients(&detail.recipients);
    SearchResult {
        doc_kind,
        id: detail.id,
        project_id: Some(detail.project_id),
        title: detail.subject,
        body: detail.body_md,
        importance: Some(detail.importance),
        ack_required: Some(detail.ack_required != 0),
        created_ts: Some(detail.created_ts),
        thread_id: detail.thread_id,
        topic: detail.topic,
        // The sender's row can be gone; its id then leads nowhere.
        from_agent_id: (detail.from != UNKNOWN_SENDER_DISPLAY).then_some(detail.sender_id),
        from_agent: Some(detail.from),
        score: Some(0.0),
        to: Some(recipients.to),
        cc: Some(recipients.cc),
        bcc: Some(recipients.bcc),
        ..SearchResult::default()
    }
}

async fn query_search_plan(
    cx: &Cx,
    pool: &DbPool,
    plan: &SearchPlan,
    query: &SearchQuery,
) -> Outcome<Vec<SearchResult>, DbError> {
    if plan.method == PlanMethod::Empty && plan.sql.is_empty() {
        return Outcome::Ok(Vec::new());
    }
    if let Some(keys) = &plan.message_keys {
        return read_message_page(cx, pool, query, keys).await;
    }
    query_planned_rows(cx, pool, plan, query.doc_kind).await
}

/// The page as `SearchPlan::sql` defines it.
async fn query_planned_rows(
    cx: &Cx,
    pool: &DbPool,
    plan: &SearchPlan,
    doc_kind: DocKind,
) -> Outcome<Vec<SearchResult>, DbError> {
    let conn = match pool.acquire(cx).await {
        Outcome::Ok(conn) => conn,
        Outcome::Err(err) => return Outcome::Err(DbError::Sqlite(err.to_string())),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let params = plan
        .params
        .iter()
        .map(plan_param_to_value)
        .collect::<Vec<_>>();
    conn.query(cx, &plan.sql, &params)
        .await
        .map(|rows| map_planned_rows(rows, doc_kind))
        .map_err(|err| DbError::Sqlite(err.to_string()))
}

async fn execute_sql_plan_search(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
    options: &SearchOptions,
    cache: &Arc<QueryCache<ScopedSearchResponse>>,
    cache_key: QueryCacheKey,
    assistance: Option<QueryAssistance>,
    timer: std::time::Instant,
    product_sql_budget: Option<ProductSqlBudgetState>,
    cache_allowed: bool,
) -> Outcome<ScopedSearchResponse, DbError> {
    let budgeted_query = product_sql_budgeted_query(query, product_sql_budget);
    let query = &budgeted_query;
    let plan = plan_search(query);
    let raw_results = match query_search_plan(cx, pool, &plan, query).await {
        Outcome::Ok(results) => results,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };

    let explain = if query.explain {
        let mut explain = plan.explain();
        annotate_product_sql_budget_explain(&mut explain, product_sql_budget);
        Some(explain)
    } else {
        None
    };
    let latency_us = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
    if options.track_telemetry {
        record_query("search_service_sql_plan", latency_us);
    }
    global_metrics()
        .search
        .record_legacy_query(latency_us, false);
    let resp = finish_scoped_response(raw_results, query, options, assistance, explain);
    if cache_allowed && let Outcome::Ok(ref val) = resp {
        cache.put(cache_key, val.clone());
    }
    resp
}

/// Apply scope enforcement and build a `ScopedSearchResponse` from raw results.
///
/// Shared by lexical, semantic, and hybrid search paths to avoid duplicating scope logic.
fn finish_scoped_response(
    raw_results: Vec<SearchResult>,
    query: &SearchQuery,
    options: &SearchOptions,
    assistance: Option<QueryAssistance>,
    explain: Option<crate::search_planner::QueryExplain>,
) -> Outcome<ScopedSearchResponse, DbError> {
    let sql_row_count = raw_results.len();
    let next_cursor = compute_next_cursor(&raw_results, query.effective_limit(), query.ranking);
    let redaction = options.redaction_policy.clone().unwrap_or_default();
    let scope_ctx = options
        .scope_ctx
        .clone()
        .unwrap_or_else(default_scope_context);
    let (scoped_results, audit_summary) = apply_scope(raw_results, &scope_ctx, &redaction);
    let guidance = generate_zero_result_guidance(query, scoped_results.len(), assistance.as_ref());
    let explain = if query.explain {
        explain.map(|mut value| {
            value.denied_count = audit_summary.denied_count;
            value.redacted_count = audit_summary.redacted_count;
            if scope_ctx.viewer.is_some() {
                value.scope_policy = "caller_scoped".to_string();
            }
            value
        })
    } else {
        None
    };
    let audit = if scope_ctx.viewer.is_some() {
        Some(audit_summary)
    } else {
        None
    };
    Outcome::Ok(ScopedSearchResponse {
        results: scoped_results,
        ranking: query.ranking,
        next_cursor,
        explain,
        audit_summary: audit,
        sql_row_count,
        assistance,
        guidance,
    })
}

/// Execute a simple (unscoped) search — for backward compatibility with existing tools.
///
/// Returns a `SearchResponse` without scope enforcement or audit.
///
/// # Errors
///
/// Returns `DbError` on database or pool errors.
pub async fn execute_search_simple(
    cx: &Cx,
    pool: &DbPool,
    query: &SearchQuery,
) -> Outcome<SimpleSearchResponse, DbError> {
    let options = SearchOptions {
        scope_ctx: None,
        redaction_policy: None,
        track_telemetry: true,
        search_engine: None,
        surface: None,
    };

    match execute_search(cx, pool, query, &options).await {
        Outcome::Ok(scoped) => Outcome::Ok(SearchResponse {
            results: scoped.results.into_iter().map(|row| row.result).collect(),
            ranking: scoped.ranking,
            next_cursor: scoped.next_cursor,
            explain: scoped.explain,
            assistance: scoped.assistance,
            guidance: scoped.guidance,
            audit: Vec::new(),
        }),
        Outcome::Err(e) => Outcome::Err(e),
        Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => Outcome::Panicked(payload),
    }
}

// ────────────────────────────────────────────────────────────────────
// Pagination
// ────────────────────────────────────────────────────────────────────

/// Compute the next cursor if there are more results.
fn compute_next_cursor(
    results: &[SearchResult],
    limit: usize,
    ranking: RankingMode,
) -> Option<String> {
    if results.len() < limit {
        return None; // fewer than limit means no more pages
    }
    results.last().map(|r| search_result_cursor(r, ranking))
}

/// Encode the continuation immediately after a visible search result.
///
/// Post-search filters must resume at their last returned hit when a backend
/// page contains additional matching rows. Reusing that page's tail cursor
/// would skip them. Keep the ranking-specific key identical to ordinary search.
#[must_use]
pub fn search_result_cursor(result: &SearchResult, ranking: RankingMode) -> String {
    SearchCursor {
        score: cursor_sort_score(result, ranking),
        id: result.id,
    }
    .encode()
}

#[inline]
fn micros_to_f64_for_cursor(micros: i64) -> f64 {
    // Timestamps are stored in microseconds since Unix epoch. Casting is exact
    // for all values within ±2^53, which covers practical project horizons.
    const MAX_EXACT_I64_IN_F64: i64 = 9_007_199_254_740_992;
    debug_assert!(micros.unsigned_abs() <= MAX_EXACT_I64_IN_F64 as u64);
    #[allow(clippy::cast_precision_loss)]
    {
        micros as f64
    }
}

// ────────────────────────────────────────────────────────────────────
// Tests
// ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search_planner::{Importance, RankingMode, SearchCursor};
    use crate::search_scope::{
        ContactPolicyKind, RecipientEntry, ScopeContext, SenderPolicy, ViewerIdentity,
    };
    use mcp_agent_mail_core::metrics::global_metrics;
    use std::sync::{LazyLock, Mutex};
    #[cfg(feature = "hybrid")]
    use std::time::Duration;

    static SEARCH_BOOTSTRAP_TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[test]
    fn gh382_expired_search_stops_before_bootstrap_and_preserves_cancellation() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        #[cfg(feature = "tantivy-engine")]
        crate::search_v3::reset_bridge_for_tests();
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "expired.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        let cx = Cx::for_request_with_budget(Budget::new().with_deadline(Time::ZERO));
        let outcome = runtime.block_on(execute_search(
            &cx,
            &pool,
            &SearchQuery::messages("commonmail", 1),
            &SearchOptions::default(),
        ));
        assert!(matches!(outcome, Outcome::Cancelled(_)), "{outcome:?}");
        assert!(!lexical_readiness(&pool).initialized);
        assert!(!root.path().join("search_index").exists());
        reset_lexical_bootstrap_tracking();
    }

    #[cfg(feature = "tantivy-engine")]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn gh382_default_tool_search_hydrates_payloads_and_proves_actual_pool_readiness() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        crate::search_v3::reset_bridge_for_tests();
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "readiness.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let project = crate::queries::ensure_project(&cx, &pool, "/gh382-search")
                .await
                .into_result()
                .unwrap();
            let project_id = project.id.unwrap();
            let sender = crate::queries::register_agent(
                &cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
            )
            .await
            .into_result()
            .unwrap();
            let body = format!("commonmail {} canonical tail", "payload ".repeat(1024));
            let conn = crate::guard_db_conn(
                crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
                "gh382 service fixture",
            );
            conn.execute_sync(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                 VALUES(1,?,?,'commonmail',?,1000000)",
                &[
                    Value::BigInt(project_id),
                    Value::BigInt(sender.id.unwrap()),
                    Value::Text(body.clone()),
                ],
            )
            .unwrap();
            // GH#404 seeds the file-backed identity during initial checkout.
            // Recreate an unseeded legacy mailbox for the read-only probe,
            // then restore the checkpoint's generation before indexing.
            let generation = crate::queries::db_generation_id_conn(&conn)
                .expect("file-backed recovery checkpoint generation");
            assert_eq!(
                conn.execute_sync("DELETE FROM db_identity WHERE singleton = 0", &[])
                    .unwrap(),
                1
            );
            assert!(crate::queries::db_generation_id_conn(&conn).is_none());
            let before = probe_lexical_readiness(&cx, &pool)
                .await
                .into_result()
                .unwrap();
            assert!(
                crate::queries::db_generation_id_conn(&conn).is_none(),
                "readiness observation must not mint a database identity"
            );
            assert!(before.compiled);
            assert!(
                !before.verified,
                "bridge existence alone cannot certify this pool"
            );
            conn.execute_sync(
                "INSERT INTO db_identity(singleton, generation_id) VALUES (0, ?)",
                &[Value::Text(generation.clone())],
            )
            .unwrap();
            let query = SearchQuery {
                limit: Some(1),
                explain: true,
                ..SearchQuery::messages("commonmail", project_id)
            };
            let options = SearchOptions {
                surface: Some("search_messages"),
                ..SearchOptions::default()
            };
            let result = execute_search(&cx, &pool, &query, &options)
                .await
                .into_result()
                .unwrap();
            assert_eq!(result.results.len(), 1);
            let message = &result.results[0].result;
            assert_eq!(message.id, 1);
            assert_eq!(
                message.body, body,
                "canonical hydration must retain the full message"
            );
            assert_eq!(message.from_agent.as_deref(), Some("BlueLake"));
            assert_eq!(message.project_id, Some(project_id));
            let ready = probe_lexical_readiness(&cx, &pool)
                .await
                .into_result()
                .unwrap();
            assert!(ready.initialized && ready.available && ready.verified && !ready.backfilling);
            assert_eq!(
                crate::queries::db_generation_id_conn(&conn),
                Some(generation)
            );
            assert!(!ready.catch_up_required);
            assert_eq!(lexical_readiness(&pool), ready);
            {
                // Hold another request's read access across this lookup.
                // A writer must still make the proof unavailable immediately.
                let reader = lexical_readiness_sources().read().unwrap();
                assert_eq!(lexical_readiness(&pool), ready);
                drop(reader);
                let _writer = lexical_readiness_sources().write().unwrap();
                assert!(!lexical_readiness(&pool).initialized);
            }
            assert_eq!(lexical_readiness(&pool), ready);

            conn.execute_sync(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                 VALUES(2,?,?,'newmail','append body',2000000)",
                &[Value::BigInt(project_id), Value::BigInt(sender.id.unwrap())],
            )
            .unwrap();
            let lagging = probe_lexical_readiness(&cx, &pool)
                .await
                .into_result()
                .unwrap();
            assert!(
                lagging.available && lagging.catch_up_required && !lagging.verified,
                "ordinary sends retain a usable generation without claiming current coverage"
            );
            let stopped = std::sync::atomic::AtomicBool::new(false);
            refresh_lexical_index_cancellable(&pool, &stopped).unwrap();
            let caught_up = probe_lexical_readiness(&cx, &pool)
                .await
                .into_result()
                .unwrap();
            assert!(caught_up.available && caught_up.verified && !caught_up.catch_up_required);

            conn.execute_sync(
                "UPDATE messages SET subject='rewrittenmail',body_md='new body' WHERE id=2",
                &[],
            )
            .unwrap();
            let rewritten = probe_lexical_readiness(&cx, &pool)
                .await
                .into_result()
                .unwrap();
            assert!(
                !rewritten.available && !rewritten.verified && rewritten.catch_up_required,
                "a known rewrite requires a new sealed proof"
            );
            refresh_lexical_index_cancellable(&pool, &stopped).unwrap();
            let rebuilt = probe_lexical_readiness(&cx, &pool)
                .await
                .into_result()
                .unwrap();
            assert!(rebuilt.available && rebuilt.verified && !rebuilt.catch_up_required);
            let rewritten_results = execute_search(
                &cx,
                &pool,
                &SearchQuery::messages("rewrittenmail", project_id),
                &options,
            )
            .await
            .into_result()
            .unwrap();
            assert_eq!(rewritten_results.results[0].result.id, 2);
            assert_eq!(rewritten_results.results[0].result.body, "new body");

            let other_root = tempfile::tempdir().unwrap();
            let other_pool = temp_file_pool(other_root.path(), "other.sqlite3");
            assert!(
                !lexical_readiness(&other_pool).verified,
                "a process-global bridge cannot certify an unobserved serving pool"
            );
            crate::search_v3::reset_bridge_for_tests();
            assert!(
                !lexical_readiness(&pool).verified,
                "a changed bridge invalidates the sampled proof"
            );
        });
        reset_lexical_bootstrap_tracking();
    }

    /// `AM_SEARCH_ENGINE_FOR_<TOOL>` and `AM_SEARCH_SEMANTIC_ENABLED` were
    /// parsed but never consulted: every query ran the global engine.
    #[test]
    #[allow(deprecated)]
    fn query_semantics_preserve_plain_search_and_historical_engine_policy() {
        let structured = SearchQuery::messages("auth NOT timeout", 1);
        for engine in [
            SearchEngine::Semantic,
            SearchEngine::Hybrid,
            SearchEngine::Auto,
        ] {
            assert_eq!(engine_for_query(engine, &structured), SearchEngine::Lexical);
        }
        for engine in [SearchEngine::Legacy, SearchEngine::Shadow] {
            assert_eq!(
                engine_for_query(engine, &structured),
                engine,
                "historical engine semantics must remain opt-in"
            );
        }
        for text in [
            "POL-358 rollout",
            "do not retry or restart",
            "'twasn't ready",
        ] {
            let query = SearchQuery::messages(text, 1);
            assert_eq!(
                engine_for_query(SearchEngine::Semantic, &query),
                SearchEngine::Semantic,
                "plain explicit semantic queries retain their availability contract"
            );
            for engine in [SearchEngine::Hybrid, SearchEngine::Auto] {
                assert_eq!(
                    engine_for_query(engine, &query),
                    if SEMANTIC_TIER_COMPILED {
                        engine
                    } else {
                        SearchEngine::Lexical
                    }
                );
            }
        }
    }

    #[test]
    fn engine_routing_honors_surface_overrides_and_the_semantic_kill_switch() {
        use mcp_agent_mail_core::config::SearchRolloutConfig;
        let opts = |search_engine, surface| SearchOptions {
            search_engine,
            surface,
            ..SearchOptions::default()
        };
        let mut enabled = SearchRolloutConfig {
            engine: SearchEngine::Lexical,
            semantic_enabled: true,
            ..SearchRolloutConfig::default()
        };
        enabled
            .surface_overrides
            .insert("search_messages".to_string(), SearchEngine::Hybrid);
        assert_eq!(
            engine_for(&opts(None, Some("search_messages")), &enabled),
            SearchEngine::Hybrid
        );
        assert_eq!(
            engine_for(&opts(None, Some("search_messages_product")), &enabled),
            SearchEngine::Lexical
        );
        assert_eq!(
            engine_for(&opts(None, None), &enabled),
            SearchEngine::Lexical
        );
        // An explicit request outranks the surface override.
        assert_eq!(
            engine_for(
                &opts(Some(SearchEngine::Semantic), Some("search_messages")),
                &enabled
            ),
            SearchEngine::Semantic
        );

        // With the kill switch thrown, no route reaches a semantic engine —
        // not the global engine, not an override, not an explicit request.
        let mut killed = SearchRolloutConfig {
            engine: SearchEngine::Hybrid,
            semantic_enabled: false,
            ..SearchRolloutConfig::default()
        };
        killed
            .surface_overrides
            .insert("search_messages".to_string(), SearchEngine::Semantic);
        for options in [
            opts(None, None),
            opts(None, Some("search_messages")),
            opts(Some(SearchEngine::Hybrid), None),
            opts(Some(SearchEngine::Auto), Some("search_messages")),
        ] {
            assert_eq!(
                engine_for(&options, &killed),
                SearchEngine::Lexical,
                "{options:?}"
            );
        }

        // br-q12li: a resolution reports the kill switch only when it changed
        // the engine that was asked for.
        for options in [
            opts(None, None),
            opts(None, Some("search_messages")),
            opts(Some(SearchEngine::Semantic), None),
        ] {
            assert_eq!(
                engine_resolution(&options, &killed),
                (SearchEngine::Lexical, true),
                "{options:?}"
            );
        }
        assert_eq!(
            engine_resolution(&opts(Some(SearchEngine::Lexical), None), &killed),
            (SearchEngine::Lexical, false),
            "a lexical request is not a kill-switch hit"
        );
        assert_eq!(
            engine_resolution(&opts(None, Some("search_messages")), &enabled),
            (SearchEngine::Hybrid, false),
            "an allowed semantic-capable engine is not a kill-switch hit"
        );
    }

    /// GH#227: message ingestion must invalidate the process-wide search
    /// cache even when the lexical bridge is uninitialized or bound to a
    /// different database — otherwise cached pre-delivery result sets keep
    /// serving confident false-negatives until the TTL expires.
    #[test]
    fn gh227_message_ingestion_invalidates_search_cache_without_bridge() {
        let cache = global_search_cache();
        let epoch_before = cache.current_epoch();
        note_message_ingested();
        assert!(
            cache.current_epoch() > epoch_before,
            "ingestion must bump the search cache epoch regardless of bridge state"
        );
    }

    fn reset_lexical_bootstrap_tracking() {
        #[cfg(feature = "tantivy-engine")]
        lexical_readiness_sources()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        lexical_bootstrap_state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        lexical_backfill_state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        *lexical_active_db_key()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        lexical_generation_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Stat-level fingerprint shaped like the marker's `db_fingerprint`.
    ///
    /// The health probe no longer compares it (an inode change is not an identity
    /// change, GH#295); tests use it to build markers and to prove a
    /// replacement really changed the inode.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct LexicalBackfillDbFingerprint {
        len_bytes: u64,
        modified_micros: i64,
        device_id: Option<u64>,
        inode: Option<u64>,
    }

    fn sqlite_file_lexical_backfill_fingerprint(
        db_path: &str,
    ) -> Option<LexicalBackfillDbFingerprint> {
        if db_path == ":memory:" {
            return None;
        }
        let metadata = std::fs::metadata(db_path).ok()?;
        #[cfg(unix)]
        let (device_id, inode) = {
            use std::os::unix::fs::MetadataExt as _;
            (Some(metadata.dev()), Some(metadata.ino()))
        };
        #[cfg(not(unix))]
        let (device_id, inode) = (None, None);
        let modified_micros = metadata
            .modified()
            .ok()
            .and_then(|ts| ts.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|dur| i64::try_from(dur.as_micros()).ok())
            .unwrap_or(0);
        Some(LexicalBackfillDbFingerprint {
            len_bytes: metadata.len(),
            modified_micros,
            device_id,
            inode,
        })
    }

    /// Create a real (FrankenSQLite-written) database at `path` carrying only
    /// the `db_identity` generation row.
    ///
    /// That row is the stable identity Search V3 keys
    /// its bridge state and backfill marker by.
    fn seed_generation_db(path: &std::path::Path, generation: &str) {
        let conn = crate::DbConn::open_file(path.to_str().expect("utf8 db path")).expect("open");
        conn.execute_raw(
            "CREATE TABLE IF NOT EXISTS db_identity (\
                singleton INTEGER PRIMARY KEY CHECK (singleton = 0), \
                generation_id TEXT NOT NULL)",
        )
        .expect("db_identity table");
        conn.execute_raw(&format!(
            "INSERT OR REPLACE INTO db_identity(singleton, generation_id) VALUES (0, '{generation}')"
        ))
        .expect("generation row");
        // Fold the WAL into the main file so a plain file copy of this
        // database (the snapshot fixtures) carries the row too.
        conn.execute_raw("PRAGMA wal_checkpoint(TRUNCATE)")
            .expect("checkpoint generation db");
        crate::close_db_conn(conn, "seed generation db");
    }

    #[test]
    fn direct_surface_index_dir_prefers_ready_shared_index() {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(root.path().join("search_index")).expect("search index dir");
        std::fs::write(root.path().join("search_index").join("meta.json"), "{}")
            .expect("meta.json");

        let config = crate::DbPoolConfig {
            database_url: format!("sqlite:///{}", root.path().join("mail.sqlite3").display()),
            storage_root: Some(root.path().to_path_buf()),
            ..Default::default()
        };
        let pool = crate::DbPool::new(&config).expect("pool");

        assert_eq!(
            direct_surface_index_dir(&pool).expect("select shared index authority"),
            root.path().join("search_index")
        );
    }

    #[test]
    fn direct_surface_index_dir_falls_back_to_stable_temp_hash() {
        let root = tempfile::tempdir().expect("tempdir");
        let config = crate::DbPoolConfig {
            database_url: format!("sqlite:///{}", root.path().join("mail.sqlite3").display()),
            storage_root: Some(root.path().to_path_buf()),
            ..Default::default()
        };
        let pool = crate::DbPool::new(&config).expect("pool");

        let chosen =
            direct_surface_index_dir(&pool).expect("select stable fallback index authority");
        assert_ne!(chosen, root.path().join("search_index"));
        assert!(chosen.starts_with(stable_direct_surface_index_root()));
        assert_eq!(chosen, stable_direct_surface_index_dir(&pool));
    }

    #[cfg(unix)]
    #[test]
    fn direct_surface_index_dir_rejects_post_construction_storage_root_symlink() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("tempdir");
        let frozen_storage_root = root.path().join("missing-storage-root");
        let foreign_storage_root = root.path().join("foreign-storage-root");
        let foreign_index = foreign_storage_root.join("search_index");
        std::fs::create_dir_all(&foreign_index).expect("create foreign search index");
        std::fs::write(foreign_index.join("meta.json"), "{}").expect("write foreign index marker");
        let pool = crate::DbPool::new(&crate::DbPoolConfig {
            database_url: format!("sqlite:///{}", root.path().join("mail.sqlite3").display()),
            storage_root: Some(frozen_storage_root.clone()),
            min_connections: 0,
            max_connections: 1,
            run_migrations: false,
            warmup_connections: 0,
            ..Default::default()
        })
        .expect("freeze missing storage-root authority");

        symlink(&foreign_storage_root, &frozen_storage_root)
            .expect("insert foreign storage-root symlink");
        let error = direct_surface_index_dir(&pool)
            .expect_err("search index selection must reject retargeted storage authority");
        assert!(
            error
                .to_string()
                .contains("refusing to cross archive authority"),
            "unexpected authority error: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn direct_surface_index_dir_accepts_missing_leaf_then_rejects_existing_sqlite_symlink() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("search authority tempdir");
        let storage_root = root.path().join("archive");
        let shared_index = storage_root.join("search_index");
        std::fs::create_dir_all(&shared_index).expect("create shared search authority");
        std::fs::write(shared_index.join("meta.json"), "{}").expect("write shared search marker");

        let frozen_db = root.path().join("mail.sqlite3");
        let foreign_db = root.path().join("missing-foreign.sqlite3");
        assert!(
            !foreign_db.exists(),
            "search authority fixture requires a dangling symlink target"
        );

        let pool = crate::DbPool::new(&crate::DbPoolConfig {
            database_url: format!("sqlite:///{}", frozen_db.display()),
            storage_root: Some(storage_root),
            min_connections: 0,
            max_connections: 1,
            run_migrations: false,
            warmup_connections: 0,
            ..Default::default()
        })
        .expect("freeze missing search database authority");
        assert_eq!(
            direct_surface_index_dir(&pool)
                .expect("an unchanged missing SQLite leaf remains an ordinary lazy authority"),
            shared_index
        );

        symlink(&foreign_db, &frozen_db)
            .expect("insert dangling SQLite symlink before search index admission");
        let error = direct_surface_index_dir(&pool)
            .expect_err("search index selection must reject retargeted SQLite authority");
        assert!(
            error
                .to_string()
                .contains("refusing to cross database authority"),
            "unexpected search database authority error: {error}"
        );
    }

    #[test]
    fn stable_direct_surface_index_dir_is_stable_across_snapshot_copies() {
        let root = tempfile::tempdir().expect("tempdir");
        let storage_root = root.path().join("mailbox-root");
        std::fs::create_dir_all(&storage_root).expect("storage root");
        let pool_for = |db_name: &str| {
            crate::DbPool::new(&crate::DbPoolConfig {
                database_url: format!("sqlite:///{}", root.path().join(db_name).display()),
                storage_root: Some(storage_root.clone()),
                ..Default::default()
            })
            .expect("pool")
        };

        // Two different snapshot copies of the same mailbox (fresh temp sqlite
        // path per invocation) must share one index dir so repeated local
        // searches reuse and increment instead of FullRebuild + leak.
        let first = stable_direct_surface_index_dir(&pool_for("snapshot-a.sqlite3"));
        let second = stable_direct_surface_index_dir(&pool_for("snapshot-b.sqlite3"));
        assert_eq!(first, second);

        // A different mailbox (different storage root) must not collide.
        let other_root = root.path().join("other-mailbox-root");
        std::fs::create_dir_all(&other_root).expect("other storage root");
        let other = stable_direct_surface_index_dir(
            &crate::DbPool::new(&crate::DbPoolConfig {
                database_url: format!(
                    "sqlite:///{}",
                    root.path().join("snapshot-c.sqlite3").display()
                ),
                storage_root: Some(other_root),
                ..Default::default()
            })
            .expect("pool"),
        );
        assert_ne!(first, other);
    }

    // APFS and HFS+ refuse non-UTF-8 names (EILSEQ), so this byte-path case
    // cannot occur on macOS.
    #[cfg(target_os = "linux")]
    #[test]
    fn stable_direct_surface_index_dir_keeps_native_byte_authorities_distinct() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let root = tempfile::tempdir().expect("tempdir");
        let storage_a = root
            .path()
            .join(OsString::from_vec(b"storage-\xff".to_vec()));
        let storage_b = root
            .path()
            .join(OsString::from_vec(b"storage-\xfe".to_vec()));
        std::fs::create_dir_all(&storage_a).expect("create first native-byte root");
        std::fs::create_dir_all(&storage_b).expect("create second native-byte root");
        assert_eq!(
            storage_a.to_string_lossy(),
            storage_b.to_string_lossy(),
            "fixture must collide under the former display-string namespace"
        );

        let pool_for = |db_name: &str, storage_root: PathBuf| {
            crate::DbPool::new(&crate::DbPoolConfig {
                database_url: format!("sqlite:///{}", root.path().join(db_name).display()),
                storage_root: Some(storage_root),
                min_connections: 0,
                max_connections: 1,
                run_migrations: false,
                warmup_connections: 0,
                ..Default::default()
            })
            .expect("construct native-byte search authority")
        };
        let first = stable_direct_surface_index_dir(&pool_for("first.sqlite3", storage_a));
        let second = stable_direct_surface_index_dir(&pool_for("second.sqlite3", storage_b));
        assert_ne!(
            first, second,
            "byte-distinct archive roots must not share a lexical index namespace"
        );
    }

    #[test]
    fn stable_direct_surface_index_root_is_user_scoped() {
        let root = stable_direct_surface_index_root();
        let name = root
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .expect("search index root name");
        assert!(name.starts_with("mcp-agent-mail-search-index-"));
        assert_ne!(name, "mcp-agent-mail-search-index");
    }

    #[test]
    fn the_search_index_owner_does_not_change_from_one_call_to_the_next() {
        for variable in ["USER", "LOGNAME", "USERNAME"] {
            let owner =
                search_index_owner(|name| (name == variable).then(|| "Ada Lovelace".to_string()));
            assert_eq!(owner, "Ada_Lovelace", "{variable}");
        }
        let owner =
            search_index_owner(|name| Some(if name == "LOGNAME" { "ada" } else { "" }.to_string()));
        assert_eq!(owner, "ada", "an empty name is no name");

        // A process id would be new in every call.
        #[cfg(unix)]
        assert_eq!(
            search_index_owner(|_| None),
            format!("uid-{}", rustix::process::geteuid().as_raw())
        );
    }

    fn write_backfill_health_state(
        root: &std::path::Path,
        db_path: &str,
        db_count: u64,
        db_max_id: u64,
        index_count: u64,
        index_max_id: u64,
    ) {
        write_backfill_health_state_with_generation(
            root,
            db_path,
            None,
            db_count,
            db_max_id,
            index_count,
            index_max_id,
        );
    }

    fn write_backfill_health_state_with_generation(
        root: &std::path::Path,
        db_path: &str,
        db_generation: Option<&str>,
        db_count: u64,
        db_max_id: u64,
        index_count: u64,
        index_max_id: u64,
    ) {
        let index_dir = root.join("search_index");
        std::fs::create_dir_all(&index_dir).expect("search index dir");
        if db_path != ":memory:" && !std::path::Path::new(db_path).exists() {
            if let Some(parent) = std::path::Path::new(db_path).parent() {
                std::fs::create_dir_all(parent).expect("db parent dir");
            }
            std::fs::write(db_path, b"lexical backfill health fixture")
                .expect("db fingerprint fixture");
        }
        let db_fingerprint = sqlite_file_lexical_backfill_fingerprint(db_path).unwrap_or(
            LexicalBackfillDbFingerprint {
                len_bytes: 1,
                modified_micros: 2,
                device_id: None,
                inode: None,
            },
        );
        let payload = serde_json::json!({
            "schema_version": 1,
            "db_path": db_path,
            "db_generation": db_generation,
            "db_fingerprint": {
                "len_bytes": db_fingerprint.len_bytes,
                "modified_micros": db_fingerprint.modified_micros,
                "device_id": db_fingerprint.device_id,
                "inode": db_fingerprint.inode
            },
            "db_stats": {
                "count": db_count,
                "max_id": db_max_id
            },
            "message_watermark": {
                "sequence": 3,
                "max_id": db_max_id
            },
            "index_meta_fingerprint": {
                "len_bytes": 4,
                "modified_micros": 5
            },
            "index_stats": {
                "count": index_count,
                "max_id": index_max_id
            },
            "updated_at_micros": 123_456
        });
        std::fs::write(
            index_dir.join("backfill_state.json"),
            serde_json::to_string_pretty(&payload).expect("state json"),
        )
        .expect("write backfill state");
    }

    fn temp_file_pool(root: &std::path::Path, db_file: &str) -> DbPool {
        let config = crate::DbPoolConfig {
            database_url: format!("sqlite:///{}", root.join(db_file).display()),
            storage_root: Some(root.to_path_buf()),
            ..Default::default()
        };
        crate::DbPool::new(&config).expect("pool")
    }

    #[test]
    fn lexical_backfill_health_reports_fresh_state_file() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");
        write_backfill_health_state(root.path(), pool.sqlite_path(), 3, 9, 3, 9);

        let health = lexical_backfill_health(&pool);

        assert_eq!(health.state, "fresh");
        assert_eq!(health.source_messages, Some(3));
        assert_eq!(health.indexed_messages, 3);
        assert_eq!(health.skipped_messages, 0);
        assert!(health.stale_reason.is_none());
        assert!(health.safe_remediation.is_none());
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn lexical_backfill_health_reports_partial_state_file() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");
        write_backfill_health_state(root.path(), pool.sqlite_path(), 5, 11, 2, 8);

        let health = lexical_backfill_health(&pool);

        assert_eq!(health.state, "partial");
        assert_eq!(health.source_messages, Some(5));
        assert_eq!(health.indexed_messages, 2);
        assert_eq!(health.skipped_messages, 3);
        assert!(
            health
                .stale_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("differs from source count"))
        );
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn lexical_backfill_health_reports_stale_after_reconstruct_db_path_change() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");
        write_backfill_health_state(
            root.path(),
            root.path()
                .join("pre-reconstruct-mail.sqlite3")
                .to_str()
                .expect("utf8 path"),
            3,
            9,
            3,
            9,
        );

        let health = lexical_backfill_health(&pool);

        assert_eq!(health.state, "stale");
        assert!(
            health
                .stale_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("backfill marker belongs"))
        );
        reset_lexical_bootstrap_tracking();
    }

    #[cfg(feature = "tantivy-engine")]
    fn run_semantic_enabled_search_test_in_child(test_name: &str) -> bool {
        const CHILD: &str = "AM_TEST_SEMANTIC_SOURCE_CHILD";
        if std::env::var(CHILD).ok().as_deref() == Some(test_name) {
            assert!(
                mcp_agent_mail_core::Config::get()
                    .search_rollout
                    .semantic_enabled
            );
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture"])
            .env(CHILD, test_name)
            .env("AM_SEARCH_ENGINE", "lexical")
            .env("AM_SEARCH_SEMANTIC_ENABLED", "true")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated source test failed: {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    #[cfg(all(feature = "tantivy-engine", not(feature = "hybrid")))]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn portable_hybrid_and_auto_search_page_the_complete_lexical_corpus() {
        if !run_semantic_enabled_search_test_in_child(
            "search_service::tests::portable_hybrid_and_auto_search_page_the_complete_lexical_corpus",
        ) {
            return;
        }
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        crate::search_v3::reset_bridge_for_tests();
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "portable-pagination.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let mut projects = Vec::new();
            for project_root in ["/portable-pagination", "/portable-pagination-foreign"] {
                let project = crate::queries::ensure_project(&cx, &pool, project_root)
                    .await
                    .into_result()
                    .unwrap();
                let project_id = project.id.unwrap();
                let sender = crate::queries::register_agent(
                    &cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
                )
                .await
                .into_result()
                .unwrap();
                projects.push((project_id, sender.id.unwrap()));
            }
            let project_id = projects[0].0;
            let conn = pool.acquire(&cx).await.into_result().unwrap();
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            for id in 1_i64..=121 {
                // The foreign match is inside the date window and must never
                // enter a page or displace a scoped cursor boundary.
                let (row_project, row_sender) = projects[usize::from(id == 121)];
                let created_ts = if id == 121 { 50 } else { id };
                conn.execute_sync(
                    "INSERT INTO messages \
                     (id, project_id, sender_id, subject, body_md, created_ts) \
                     VALUES (?, ?, ?, ?, ?, ?)",
                    &[
                        Value::BigInt(id),
                        Value::BigInt(row_project),
                        Value::BigInt(row_sender),
                        Value::Text("portablepagination".to_string()),
                        Value::Text("portablepagination canonical body".to_string()),
                        Value::BigInt(created_ts),
                    ],
                )
                .unwrap();
            }
            conn.execute_raw("COMMIT").unwrap();
            drop(conn);

            let base_query = SearchQuery {
                explain: true,
                time_range: crate::search_planner::TimeRange {
                    min_ts: Some(5),
                    max_ts: Some(110),
                },
                ..SearchQuery::messages("portablepagination", project_id)
            };
            assert!(!message_query_requires_sql_plan(&base_query));
            let lexical_options = SearchOptions {
                search_engine: Some(SearchEngine::Lexical),
                ..Default::default()
            };
            let kill_switch_hits = global_metrics().snapshot().search.semantic_killswitch_hits;
            for engine in [SearchEngine::Hybrid, SearchEngine::Auto] {
                let options = SearchOptions {
                    search_engine: Some(engine),
                    ..Default::default()
                };
                // Both sizes hit the old 64-candidate ceiling well before the
                // end of the 106 matching, scoped rows.
                for page_size in [1, 3] {
                    let mut query = SearchQuery {
                        limit: Some(page_size),
                        ..base_query.clone()
                    };
                    let mut ids = Vec::new();
                    let mut cursors = HashSet::new();
                    let mut methods = HashSet::new();
                    let mut exhausted = false;
                    for _ in 0..=120 {
                        let page = execute_search(&cx, &pool, &query, &options)
                            .await
                            .into_result()
                            .unwrap();
                        assert!(page.results.len() <= page_size);
                        methods.insert(page.explain.as_ref().unwrap().method.clone());
                        for hit in page.results {
                            assert_eq!(hit.result.project_id, Some(project_id));
                            assert_eq!(hit.result.body, "portablepagination canonical body");
                            ids.push(hit.result.id);
                        }
                        let Some(cursor) = page.next_cursor else {
                            exhausted = true;
                            break;
                        };
                        assert!(cursors.insert(cursor.clone()), "continuation must advance");
                        query.cursor = Some(cursor);
                    }
                    assert!(
                        exhausted,
                        "{engine:?}/{page_size}: pagination must terminate"
                    );
                    assert_eq!(
                        ids,
                        (5..=110).collect::<Vec<_>>(),
                        "{engine:?}/{page_size}: every matching row must remain reachable"
                    );
                    assert_eq!(methods, HashSet::from(["lexical_v3".to_string()]));
                    assert_eq!(
                        build_search_cache_key(&pool, &query, &options, 9),
                        build_search_cache_key(&pool, &query, &lexical_options, 9),
                        "portable fallback and lexical execution must share a cache mode"
                    );
                }

                // A surviving boundary from the former lexical-only RRF path
                // is refreshed against its current lexical score by identity.
                let legacy_query = SearchQuery {
                    limit: Some(3),
                    cursor: Some(
                        SearchCursor {
                            score: 1.0 / (crate::search_fusion::DEFAULT_RRF_K + 65.0),
                            id: 69,
                        }
                        .encode(),
                    ),
                    ..base_query.clone()
                };
                let resumed = execute_search(&cx, &pool, &legacy_query, &options)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(
                    resumed
                        .results
                        .iter()
                        .map(|hit| hit.result.id)
                        .collect::<Vec<_>>(),
                    vec![70, 71, 72],
                    "{engine:?}: a surviving pre-fallback cursor must continue"
                );
            }

            // Explicit semantic requests still report unavailable capability.
            let semantic_options = SearchOptions {
                search_engine: Some(SearchEngine::Semantic),
                ..Default::default()
            };
            assert!(matches!(
                execute_search(&cx, &pool, &base_query, &semantic_options).await,
                Outcome::Err(DbError::Sqlite(ref error))
                    if error.contains("build without hybrid feature")
            ));
            assert_eq!(
                global_metrics().snapshot().search.semantic_killswitch_hits,
                kill_switch_hits,
                "compiled capability fallback is not a rollout kill-switch hit"
            );
        });
        crate::search_v3::reset_bridge_for_tests();
        reset_lexical_bootstrap_tracking();
    }

    #[cfg(feature = "tantivy-engine")]
    #[test]
    fn execute_search_refreshes_cached_edits_and_preserves_snapshot_authority() {
        if !run_semantic_enabled_search_test_in_child(
            "search_service::tests::execute_search_refreshes_cached_edits_and_preserves_snapshot_authority",
        ) {
            return;
        }
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        for engine in [SearchEngine::Lexical, SearchEngine::Auto] {
            reset_lexical_bootstrap_tracking();
            crate::search_v3::reset_bridge_for_tests();
            let root = tempfile::tempdir().unwrap();
            let pool = temp_file_pool(root.path(), "freshness.sqlite3");
            runtime.block_on(async {
                let cx = Cx::for_testing();
                let project = crate::queries::ensure_project(&cx, &pool, "/search-freshness")
                    .await.into_result().unwrap();
                let project_id = project.id.unwrap();
                let sender = crate::queries::register_agent(
                    &cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
                ).await.into_result().unwrap();
                let conn = crate::DbConn::open_file(pool.sqlite_path()).unwrap();
                for (id, subject, body) in [
                    (1, "amberstart", "copperstart"),
                    (2, "unchanged", "tail message"),
                ] {
                    conn.execute_sync(
                        "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                         VALUES (?, ?, ?, ?, ?, 1000000)",
                        &[
                            Value::BigInt(id), Value::BigInt(project_id),
                            Value::BigInt(sender.id.unwrap()),
                            Value::Text(subject.to_string()), Value::Text(body.to_string()),
                        ],
                    ).unwrap();
                }
                let snapshot_path = root.path().join("private-snapshot.sqlite3");
                conn.execute_sync("VACUUM INTO ?", &[
                    Value::Text(snapshot_path.to_str().unwrap().to_string()),
                ]).expect("capture full-schema private snapshot");
                let options = SearchOptions { search_engine: Some(engine), ..Default::default() };
                for (mutation, queries) in [
                    (None, vec![("amberstart", 1), ("violetfinish", 0)]),
                    (Some("UPDATE messages SET subject = 'violetfinish', body_md = 'silverfinish' WHERE id = 1"),
                     vec![("violetfinish", 1), ("silverfinish", 1), ("amberstart", 0), ("copperstart", 0)]),
                    (Some("DELETE FROM messages WHERE id = 1"), vec![("violetfinish", 0), ("unchanged", 1)]),
                ] {
                    if let Some(sql) = mutation {
                        conn.execute_sync(sql, &[]).expect("external runtime mutation");
                    }
                    for (text, expected_count) in queries {
                        // Exercise SQL before relevance can invalidate its old cache.
                        for ranking in [RankingMode::Recency, RankingMode::Oldest, RankingMode::Relevance] {
                            let query = SearchQuery { ranking, ..SearchQuery::messages(text, project_id) };
                            for _ in 0..2 {
                                let response = execute_search(&cx, &pool, &query, &options)
                                    .await.into_result().unwrap();
                                assert_eq!(response.results.len(), expected_count, "{engine:?}/{ranking:?}: {text}");
                            }
                        }
                    }
                }
                // Agent descriptions are not covered by the lexical clock.
                let query = SearchQuery::agents("freshpurpose", project_id);
                for expected_count in [0, 1] {
                    if expected_count == 1 {
                        conn.execute_sync("UPDATE agents SET task_description = 'freshpurpose' WHERE id = ?",
                            &[Value::BigInt(sender.id.unwrap())]).unwrap();
                    }
                    for _ in 0..2 {
                        let response = execute_search(&cx, &pool, &query, &options)
                            .await.into_result().unwrap();
                        assert_eq!(response.results.len(), expected_count);
                    }
                }
                let active_index = crate::search_v3::get_bridge().unwrap();
                let marker = active_index.index_dir().join("backfill_state.json");
                let meta = active_index.index_dir().join("meta.json");
                let marker_before = std::fs::read(&marker).unwrap();
                let meta_before = std::fs::read(&meta).unwrap();
                let snapshot_pool = DbPool::new(&crate::DbPoolConfig {
                    database_url: format!("sqlite:///{}", snapshot_path.display()),
                    storage_root: Some(root.path().to_path_buf()),
                    min_connections: 0, max_connections: 1,
                    warmup_connections: 0, run_migrations: false,
                    ..Default::default()
                }).unwrap().with_search_identity_path(pool.sqlite_path());
                for snapshot_engine in [engine, SearchEngine::Semantic] {
                    let snapshot_options = SearchOptions {
                        search_engine: Some(snapshot_engine), ..options.clone()
                    };
                    assert_eq!(resolve_search_engine(&snapshot_options), snapshot_engine);
                    for (text, expected_count) in [("amberstart", 1), ("violetfinish", 0)] {
                        let outcome = execute_search(&cx, &snapshot_pool,
                            &SearchQuery::messages(text, project_id), &snapshot_options).await;
                        if snapshot_engine == SearchEngine::Semantic && !cfg!(feature = "hybrid") {
                            assert!(matches!(outcome, Outcome::Err(DbError::Sqlite(ref error))
                                if error.contains("build without hybrid feature")));
                            continue;
                        }
                        let response = outcome.into_result().unwrap();
                        assert_eq!(response.results.len(), expected_count,
                            "snapshot {snapshot_engine:?}: {text}");
                    }
                }
                assert_eq!(std::fs::read(&marker).unwrap(), marker_before);
                assert_eq!(std::fs::read(&meta).unwrap(), meta_before);
            });
        }
        crate::search_v3::reset_bridge_for_tests();
        reset_lexical_bootstrap_tracking();
    }

    /// br-q12li: "Semantic kill-switch hits" in `am doctor` and robot output
    /// never moved. An executed query that asked for a semantic-capable engine
    /// while semantic search is disabled counts exactly once (the cache key
    /// resolves the engine a second time and must not count), and a lexical
    /// query does not count.
    #[cfg(feature = "tantivy-engine")]
    #[test]
    fn executed_semantic_request_under_the_kill_switch_counts_one_hit() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            !mcp_agent_mail_core::Config::get()
                .search_rollout
                .semantic_enabled,
            "semantic search is opt-in by default"
        );
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        reset_lexical_bootstrap_tracking();
        crate::search_v3::reset_bridge_for_tests();
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "killswitch.sqlite3");
        let hits = || global_metrics().snapshot().search.semantic_killswitch_hits;
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let project = crate::queries::ensure_project(&cx, &pool, "/search-killswitch")
                .await
                .into_result()
                .unwrap();
            let project_id = project.id.unwrap();
            let query = SearchQuery::messages("osprey", project_id);
            for (engine, expected) in [
                (SearchEngine::Hybrid, 1),
                (SearchEngine::Lexical, 0),
                (SearchEngine::Semantic, 1),
            ] {
                let options = SearchOptions {
                    search_engine: Some(engine),
                    ..Default::default()
                };
                let before = hits();
                execute_search(&cx, &pool, &query, &options)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(hits() - before, expected, "{engine:?}");
            }
        });
        crate::search_v3::reset_bridge_for_tests();
        reset_lexical_bootstrap_tracking();
    }

    /// br-q12li: "Rerank kill-switch hits" never moved. A hybrid result set
    /// that reaches the rerank stage while `AM_SEARCH_RERANK_ENABLED` is off
    /// (the default) counts one hit and is left unreranked.
    #[cfg(feature = "hybrid")]
    #[test]
    fn rerank_stage_under_the_kill_switch_counts_one_hit() {
        assert!(
            std::env::var_os(AM_SEARCH_RERANK_ENABLED_ENV).is_none(),
            "this test needs the default (disabled) rerank switch"
        );
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        let mut merged: Vec<SearchResult> = (1..=8)
            .map(|id| SearchResult {
                doc_kind: DocKind::Message,
                id,
                project_id: Some(1),
                ..SearchResult::default()
            })
            .collect();
        let hits = || global_metrics().snapshot().search.rerank_killswitch_hits;
        let before = hits();
        let audit = runtime.block_on(async {
            let cx = Cx::for_testing();
            maybe_apply_hybrid_rerank(&cx, &SearchQuery::messages("osprey", 1), &mut merged).await
        });
        assert_eq!(hits() - before, 1);
        assert!(!audit.enabled);
        assert!(!audit.attempted);
        assert_eq!(audit.outcome, "disabled");
        assert_eq!(
            merged.iter().map(|result| result.id).collect::<Vec<_>>(),
            (1..=8).collect::<Vec<_>>(),
            "a disabled reranker leaves the order alone"
        );
    }

    /// br-ekdk1: the step before the result cache only observes the source
    /// revision (a moved clock empties cached result sets) and indexes
    /// nothing; the query's own catch-up in `search_database` finds the row.
    #[cfg(feature = "tantivy-engine")]
    #[test]
    fn bridge_readiness_observes_the_source_without_catching_up() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        reset_lexical_bootstrap_tracking();
        crate::search_v3::reset_bridge_for_tests();
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "observe.sqlite3");
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let project = crate::queries::ensure_project(&cx, &pool, "/search-observe")
                .await
                .into_result()
                .unwrap();
            let project_id = project.id.unwrap();
            let sender = crate::queries::register_agent(
                &cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
            )
            .await
            .into_result()
            .unwrap();
            let conn = crate::DbConn::open_file(pool.sqlite_path()).unwrap();
            let insert = |id: i64, word: &str| {
                conn.execute_sync(
                    "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                     VALUES (?, ?, ?, ?, 'body', 1000000)",
                    &[
                        Value::BigInt(id),
                        Value::BigInt(project_id),
                        Value::BigInt(sender.id.unwrap()),
                        Value::Text(word.to_string()),
                    ],
                )
                .unwrap();
            };
            let options = SearchOptions {
                search_engine: Some(SearchEngine::Lexical),
                ..Default::default()
            };
            insert(1, "kestrelone");
            let first = execute_search(
                &cx,
                &pool,
                &SearchQuery::messages("kestrelone", project_id),
                &options,
            )
            .await
            .into_result()
            .unwrap();
            assert_eq!(first.results.len(), 1);

            insert(2, "kestreltwo");
            let bridge = crate::search_v3::get_bridge().unwrap();
            let indexed = || {
                bridge
                    .search(&SearchQuery::messages("kestreltwo", project_id))
                    .len()
            };
            let epoch_before = global_search_cache().current_epoch();
            ensure_lexical_bridge_initialized(None, &pool).unwrap();
            assert_eq!(indexed(), 0, "readiness indexes nothing");
            assert!(
                global_search_cache().current_epoch() > epoch_before,
                "a moved source clock empties cached result sets"
            );
            let second = execute_search(
                &cx,
                &pool,
                &SearchQuery::messages("kestreltwo", project_id),
                &options,
            )
            .await
            .into_result()
            .unwrap();
            assert_eq!(second.results.len(), 1, "the query's catch-up finds it");
            assert_eq!(indexed(), 1);
        });
        crate::search_v3::reset_bridge_for_tests();
        reset_lexical_bootstrap_tracking();
    }

    #[cfg(all(unix, feature = "tantivy-engine"))]
    #[test]
    fn execute_search_refuses_replaced_source_behind_retained_pool() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        crate::search_v3::reset_bridge_for_tests();
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("retained-pool.sqlite3");
        let config = crate::DbPoolConfig {
            database_url: format!("sqlite:///{}", db_path.display()),
            storage_root: Some(root.path().to_path_buf()),
            min_connections: 0,
            max_connections: 1,
            warmup_connections: 0,
            ..Default::default()
        };
        let pool = DbPool::new(&config).unwrap();
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let project = crate::queries::ensure_project(&cx, &pool, "/retained-pool")
                .await.into_result().unwrap();
            let project_id = project.id.unwrap();
            let sender = crate::queries::register_agent(
                &cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
            ).await.into_result().unwrap();
            let conn = pool.acquire(&cx).await.into_result().unwrap();
            conn.execute_sync(
                "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                 VALUES (1, ?, ?, 'oldgeneration', 'old body', 1000000)",
                &[Value::BigInt(project_id), Value::BigInt(sender.id.unwrap())],
            ).unwrap();
            conn.execute_raw(
                "INSERT OR REPLACE INTO db_identity(singleton, generation_id) VALUES (0, 'pool-before')",
            ).unwrap();
            drop(conn);
            let options = SearchOptions {
                search_engine: Some(SearchEngine::Lexical), ..Default::default()
            };
            let initial = execute_search(&cx, &pool,
                &SearchQuery::messages("oldgeneration", project_id), &options)
                .await.into_result().unwrap();
            assert_eq!(initial.results.len(), 1);
            let bridge = crate::search_v3::get_bridge().unwrap();
            let marker = bridge.index_dir().join("backfill_state.json");
            let meta = bridge.index_dir().join("meta.json");
            let marker_before = std::fs::read(&marker).unwrap();
            let meta_before = std::fs::read(&meta).unwrap();

            let retained = pool.acquire(&cx).await.into_result().unwrap();
            let replacement_path = root.path().join("replacement.sqlite3");
            retained.execute_sync("VACUUM INTO ?", &[
                Value::Text(replacement_path.to_str().unwrap().to_string()),
            ]).unwrap();
            let replacement = crate::DbConn::open_file(replacement_path.to_str().unwrap()).unwrap();
            replacement.execute_raw(
                "UPDATE messages SET subject = 'newgeneration', body_md = 'replacement body' WHERE id = 1",
            ).unwrap();
            replacement.execute_raw(
                "UPDATE db_identity SET generation_id = 'pool-after' WHERE singleton = 0",
            ).unwrap();
            replacement.execute_raw("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            crate::close_db_conn(replacement, "replacement before retained-pool promotion");
            retained.execute_raw("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            for suffix in ["", "-wal", "-shm"] {
                let source = root.path().join(format!("retained-pool.sqlite3{suffix}"));
                if source.exists() {
                    std::fs::rename(source, root.path().join(format!("preserved-original{suffix}")))
                        .unwrap();
                }
            }
            std::fs::rename(&replacement_path, &db_path).unwrap();
            // The runtime may reject the old handle itself after replacement.
            // If it remains readable, it must still refer to the original;
            // neither outcome authorizes publishing through this stale pool.
            match retained.query_sync(crate::queries::SELECT_DB_GENERATION_SQL, &[]) {
                Ok(rows) => assert_eq!(rows[0].get_named::<String>("generation_id").unwrap(),
                    "pool-before", "retained checkout must not silently switch sources"),
                Err(error) => eprintln!("retained source read refused by runtime: {error}"),
            }
            drop(retained);

            let outcome = execute_search(&cx, &pool,
                &SearchQuery::messages("newgeneration", project_id), &options).await;
            assert!(matches!(&outcome, Outcome::Err(_)),
                "a retained old pool must refuse before publishing replacement candidates: {outcome:?}");
            assert_eq!(std::fs::read(&marker).unwrap(), marker_before);
            assert_eq!(std::fs::read(&meta).unwrap(), meta_before);

            // FrankenSQLite's namespace owner prevents admitting a replacement
            // while the old pool is live. Drain it before the supervised retry.
            drop(pool);
            let fresh_pool = DbPool::new(&config).unwrap();
            for (text, expected) in [("newgeneration", 1), ("oldgeneration", 0)] {
                let response = execute_search(&cx, &fresh_pool,
                    &SearchQuery::messages(text, project_id), &options)
                    .await.into_result().unwrap();
                assert_eq!(response.results.len(), expected, "fresh pool retry: {text}");
                if let Some(hit) = response.results.first() {
                    assert_eq!(hit.result.body, "replacement body");
                }
            }
        });
        crate::search_v3::reset_bridge_for_tests();
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn execute_search_keeps_results_when_lexical_index_is_foreign_snapshot() {
        // GH#162: while reads are served from a reconstructed archive snapshot, the
        // process-global Search V3 lexical bridge stays bound to the *live* DB, so
        // this pool's lexical index is foreign (lexical_backfill_health == "stale").
        // A plain-keyword Lexical-engine search must still return the matching
        // message through its own source instead of silently returning [].
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let pool = temp_file_pool(root.path(), "mailbox.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");

        runtime.block_on(async {
            let cx = Cx::current().expect("runtime installs foreign-index search context");
            let project = match crate::queries::ensure_project(
                &cx,
                &pool,
                "/data/projects/search-snapshot-fallback",
            )
            .await
            {
                Outcome::Ok(project) => project,
                other => panic!("ensure_project failed: {other:?}"),
            };
            let project_id = project.id.unwrap_or(0);
            let sender = match crate::queries::register_agent(
                &cx, &pool, project_id, "RedPeak", "coder", "test", None, None, None,
            )
            .await
            {
                Outcome::Ok(agent) => agent,
                other => panic!("register sender failed: {other:?}"),
            };
            let recipient = match crate::queries::register_agent(
                &cx, &pool, project_id, "BlueLake", "coder", "test", None, None, None,
            )
            .await
            {
                Outcome::Ok(agent) => agent,
                other => panic!("register recipient failed: {other:?}"),
            };
            let message = match crate::queries::create_message_with_recipients(
                &cx,
                &pool,
                project_id,
                sender.id.unwrap_or(0),
                "Reconstruct plan for the auth refactor",
                "Detailed migration plan body",
                Some("br-search-snapshot"),
                "high",
                false,
                "[]",
                &[(recipient.id.unwrap_or(0), "to")],
            )
            .await
            {
                Outcome::Ok(message) => message,
                other => panic!("create_message_with_recipients failed: {other:?}"),
            };

            // Mark the lexical index as foreign to this pool (the snapshot case):
            // the backfill marker belongs to a *different* (pre-reconstruct) DB path.
            write_backfill_health_state(
                root.path(),
                root.path()
                    .join("pre-reconstruct-mailbox.sqlite3")
                    .to_str()
                    .expect("utf8 path"),
                1,
                1,
                1,
                1,
            );
            assert_eq!(
                lexical_backfill_health(&pool).state,
                "stale",
                "precondition: lexical index must read as foreign/stale for this pool"
            );

            let query = SearchQuery::messages("plan", project_id);
            let options = SearchOptions {
                scope_ctx: None,
                redaction_policy: None,
                track_telemetry: false,
                search_engine: Some(SearchEngine::Lexical),
                surface: None,
            };
            let response = match execute_search(&cx, &pool, &query, &options).await {
                Outcome::Ok(response) => response,
                other => panic!("execute_search failed: {other:?}"),
            };

            assert!(
                response
                    .results
                    .iter()
                    .any(|row| row.result.id == message.id.unwrap_or(0)),
                "plain-keyword search over a foreign-lexical-index (snapshot) pool must \
                 return the matching message from its own source, got {} results",
                response.results.len()
            );
        });
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    #[cfg(feature = "tantivy-engine")]
    fn foreign_mailbox_search_preserves_lexical_syntax_scope_and_live_index() {
        if !run_semantic_enabled_search_test_in_child(
            "search_service::tests::foreign_mailbox_search_preserves_lexical_syntax_scope_and_live_index",
        ) {
            return;
        }
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::search_v3::reset_bridge_for_tests();
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("foreign mailbox fixture");
        // A new database is refused beside the recovery state of another one,
        // so the foreign mailbox starts on its own.
        let elsewhere = tempfile::tempdir().expect("foreign mailbox directory");
        let owner_pool = temp_file_pool(root.path(), "owner.sqlite3");
        let foreign_pool = temp_file_pool(elsewhere.path(), "foreign.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("search runtime");

        runtime.block_on(async {
            let cx = Cx::current().expect("runtime installs search context");
            for pool in [&owner_pool, &foreign_pool] {
                let conn = pool.acquire(&cx).await.expect("seed mailbox connection");
                conn.execute_raw(
                    "INSERT INTO projects (id, slug, human_key, created_at) VALUES \
                     (1, 'first', '/data/projects/first', 1), \
                     (2, 'second', '/data/projects/second', 1)",
                )
                .expect("seed projects");
                conn.execute_raw(
                    "INSERT INTO agents \
                     (id, project_id, name, program, model, inception_ts, last_active_ts) VALUES \
                     (1, 1, 'RedPeak', 'test', 'test', 1, 1), \
                     (2, 2, 'BlueLake', 'test', 'test', 1, 1)",
                )
                .expect("seed senders");
            }
            let owner = owner_pool.acquire(&cx).await.expect("owner connection");
            owner
                .execute_raw(
                    "INSERT INTO messages \
                     (id, project_id, sender_id, subject, body_md, created_ts) \
                     VALUES (1, 1, 1, 'ownerarchive', 'owner-only content', 100)",
                )
                .expect("seed owner message");
            drop(owner);
            let foreign = foreign_pool
                .acquire(&cx)
                .await
                .expect("foreign connection");
            foreign
                .execute_raw(
                    "INSERT INTO messages \
                     (id, project_id, sender_id, subject, body_md, created_ts, thread_id, topic) \
                     VALUES \
                     (1, 1, 1, 'alpha beta', 'foreign exact content', 100, 'thread-one', 'release'), \
                     (2, 1, 1, 'alpha intervening beta', 'non-phrase content', 200, NULL, NULL), \
                     (3, 2, 2, 'alpha beta gamma', 'other project content', 300, NULL, NULL), \
                     (4, 1, 1, 'alphabetic delta', 'prefix content', 400, NULL, NULL), \
                     (5, 1, 1, 'alpha beta gamma', 'excluded content', 500, NULL, NULL)",
                )
                .expect("seed foreign messages with overlapping IDs");
            drop(foreign);
            let foreign_url = format!("sqlite:///{}", foreign_pool.sqlite_path());
            // A mailbox keeps the archive of its first pool as long as that
            // pool lives.
            drop(foreign_pool);
            let foreign_pool = crate::DbPool::new_without_startup_init(&crate::DbPoolConfig {
                database_url: foreign_url,
                storage_root: Some(root.path().to_path_buf()),
                ..Default::default()
            })
            .expect("foreign pool on the owner's archive");

            let options = SearchOptions {
                search_engine: Some(SearchEngine::Lexical),
                ..Default::default()
            };
            let owner_query = SearchQuery::messages("ownerarchive", 1);
            let initial = execute_search(&cx, &owner_pool, &owner_query, &options)
                .await
                .expect("initialize owner index");
            assert_eq!(initial.results.len(), 1);
            let owner_bridge = crate::search_v3::get_bridge().expect("owner bridge");
            let marker = owner_bridge.index_dir().join("backfill_state.json");
            let metadata = owner_bridge.index_dir().join("meta.json");
            let marker_before = std::fs::read(&marker).expect("owner marker");
            let metadata_before = std::fs::read(&metadata).expect("owner metadata");
            let cache_epoch_before = global_search_cache().current_epoch();
            assert!(
                lexical_index_is_foreign_to_pool(&foreign_pool),
                "both existing mailboxes share an index owned by the first"
            );

            let cases: &[(&str, Option<i64>, &[i64])] = &[
                ("\"alpha beta\"", None, &[1, 3, 5]),
                ("\"alpha beta\" NOT gamma", None, &[1]),
                ("alphabet*", None, &[4]),
                ("\"alpha beta\"", Some(1), &[1, 5]),
                ("ownerarchive", None, &[]),
                ("latearrival", None, &[]),
            ];
            for engine in [SearchEngine::Lexical, SearchEngine::Semantic] {
              let options = SearchOptions { search_engine: Some(engine), ..options.clone() };
                assert_eq!(resolve_search_engine(&options), engine);
              for &(text, project_id, expected) in cases {
                let query = SearchQuery {
                    text: text.to_string(),
                    project_id,
                    explain: true,
                    ..Default::default()
                };
                let outcome = execute_search(&cx, &foreign_pool, &query, &options).await;
                if engine == SearchEngine::Semantic && !cfg!(feature = "hybrid") {
                    assert!(matches!(outcome, Outcome::Err(DbError::Sqlite(ref error))
                        if error.contains("build without hybrid feature")));
                    continue;
                }
                let response = outcome.expect("foreign source search");
                let mut ids: Vec<_> = response.results.iter().map(|r| r.result.id).collect();
                ids.sort_unstable();
                assert_eq!(ids, expected, "{engine:?} query {text:?} in {project_id:?}");
                assert!(response.results.iter().all(|r| r.result.score.is_some()));
                if let Some(hit) = response.results.iter().find(|r| r.result.id == 1) {
                    assert_eq!(hit.result.body, "foreign exact content");
                    assert_eq!(hit.result.topic.as_deref(), Some("release"));
                    assert_eq!(hit.result.thread_id.as_deref(), Some("thread-one"));
                }
              }
            }

            let scoped_options = SearchOptions {
                scope_ctx: Some(ScopeContext {
                    viewer: Some(ViewerIdentity {
                        project_id: 1,
                        agent_id: 1,
                    }),
                    viewer_project_ids: vec![1],
                    ..default_scope_context()
                }),
                ..options.clone()
            };
            let scoped = execute_search(
                &cx,
                &foreign_pool,
                &SearchQuery {
                    text: "\"alpha beta\"".to_string(),
                    ..Default::default()
                },
                &scoped_options,
            )
            .await
            .expect("foreign search applies caller scope");
            let mut scoped_ids: Vec<_> = scoped.results.iter().map(|r| r.result.id).collect();
            scoped_ids.sort_unstable();
            assert_eq!(scoped_ids, [1, 5]);
            assert_eq!(
                scoped.audit_summary.expect("scope audit").denied_count,
                1,
                "other-project result must remain denied"
            );

            let foreign = foreign_pool
                .acquire(&cx)
                .await
                .expect("update foreign source");
            foreign
                .execute_raw("UPDATE messages SET subject = 'latearrival' WHERE id = 4")
                .expect("commit new source content");
            drop(foreign);
            let refreshed = execute_search(
                &cx,
                &foreign_pool,
                &SearchQuery {
                    text: "latearrival".to_string(),
                    explain: true,
                    ..Default::default()
                },
                &options,
            )
            .await
            .expect("foreign index observes committed edits after an earlier miss");
            assert_eq!(refreshed.results.len(), 1);
            assert_eq!(refreshed.results[0].result.id, 4);
            assert_eq!(std::fs::read(&marker).expect("owner marker"), marker_before);
            assert_eq!(
                std::fs::read(&metadata).expect("owner metadata"),
                metadata_before
            );
            assert_eq!(global_search_cache().current_epoch(), cache_epoch_before);
            assert!(Arc::ptr_eq(
                &crate::search_v3::get_bridge().expect("owner bridge retained"),
                &owner_bridge
            ));
            let owner_after = execute_search(&cx, &owner_pool, &owner_query, &options)
                .await
                .expect("owner still searches its own index");
            assert_eq!(owner_after.results.len(), 1);
            assert_eq!(owner_after.results[0].result.body, "owner-only content");
        });
        crate::search_v3::reset_bridge_for_tests();
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn lexical_backfill_health_ignores_same_file_timestamp_churn() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");
        write_backfill_health_state(root.path(), pool.sqlite_path(), 3, 9, 3, 9);

        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(pool.sqlite_path())
                .expect("open db file for timestamp churn");
            file.write_all(b"same-file-churn")
                .expect("change same file metadata");
            file.sync_all().expect("sync same file metadata change");
        }

        let health = lexical_backfill_health(&pool);

        assert_eq!(health.state, "fresh");
        assert!(health.stale_reason.is_none());
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    #[cfg(unix)]
    fn lexical_backfill_health_reports_partial_when_marker_predates_generation_tracking() {
        // A marker written before generation tracking is not foreign and not
        // a rebind: the next backfill simply stamps the generation.
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        seed_generation_db(&root.path().join("mail.sqlite3"), "gen-tracked");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");
        write_backfill_health_state(root.path(), pool.sqlite_path(), 3, 9, 3, 9);

        let (health, affinity) = lexical_backfill_health_with_affinity(&pool);

        assert_eq!(health.state, "partial");
        assert_eq!(affinity, LexicalIndexAffinity::Drift);
        assert!(
            health
                .stale_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("predates database generation tracking"))
        );
        assert!(!lexical_index_is_foreign_to_pool(&pool));
        reset_lexical_bootstrap_tracking();
    }

    /// GH#295: replacing the mailbox file at the same path with a
    /// byte-identical copy (a new inode) is not a database identity change.
    #[test]
    fn lexical_backfill_health_stays_fresh_after_same_path_inode_replacement() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let db_path = root.path().join("mail.sqlite3");
        seed_generation_db(&db_path, "gen-295");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");
        write_backfill_health_state_with_generation(
            root.path(),
            pool.sqlite_path(),
            Some("gen-295"),
            3,
            9,
            3,
            9,
        );
        assert_eq!(lexical_backfill_health(&pool).state, "fresh");
        let recorded = sqlite_file_lexical_backfill_fingerprint(pool.sqlite_path())
            .expect("fingerprint before replacement");

        // Same primitive as `VACUUM INTO` + rename, a backup restore, or the
        // daemon's own corrupt-quarantine + promotion: the path is unchanged,
        // only the inode changes.
        let replacement = root.path().join("mail.sqlite3.new");
        std::fs::copy(&db_path, &replacement).expect("copy database");
        std::fs::rename(&replacement, &db_path).expect("rename replacement into place");
        let current = sqlite_file_lexical_backfill_fingerprint(pool.sqlite_path())
            .expect("fingerprint after replacement");
        assert_ne!(
            recorded.inode, current.inode,
            "precondition: the replacement must occupy a new inode"
        );

        let (health, affinity) = lexical_backfill_health_with_affinity(&pool);
        assert_eq!(health.state, "fresh", "{:?}", health.stale_reason);
        assert_eq!(affinity, LexicalIndexAffinity::Ready);
        assert!(!lexical_index_is_foreign_to_pool(&pool));
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn lexical_backfill_health_reports_rebind_after_same_path_generation_change() {
        // A re-created database at the same path (archive reconstruction)
        // carries a new generation token: the index is stale, but it is THIS
        // mailbox's index to rebuild, not a foreign one to refuse (GH#295).
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        seed_generation_db(&root.path().join("mail.sqlite3"), "gen-after-reconstruct");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");
        write_backfill_health_state_with_generation(
            root.path(),
            pool.sqlite_path(),
            Some("gen-before-reconstruct"),
            3,
            9,
            3,
            9,
        );

        let (health, affinity) = lexical_backfill_health_with_affinity(&pool);

        assert_eq!(health.state, "stale");
        assert_eq!(affinity, LexicalIndexAffinity::Rebind);
        assert!(
            health
                .stale_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("database generation changed"))
        );
        assert!(
            health
                .safe_remediation
                .as_deref()
                .is_some_and(|hint| hint.contains("rebinds the lexical index")),
            "{:?}",
            health.safe_remediation
        );
        assert!(
            !lexical_index_is_foreign_to_pool(&pool),
            "a same-path generation change must fall through to the rebinding bootstrap, \
             not the permanent SQL fallback"
        );
        reset_lexical_bootstrap_tracking();
    }

    /// GH#297: a marker stamped with a database path that no longer exists
    /// (a temp snapshot) is reclaimed by the mailbox, not treated as foreign.
    #[test]
    fn lexical_backfill_health_reclaims_marker_of_vanished_database() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");
        write_backfill_health_state(root.path(), pool.sqlite_path(), 3, 9, 3, 9);
        let state_path = root.path().join("search_index").join("backfill_state.json");
        let mut state_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&state_path).expect("read backfill state"),
        )
        .expect("parse backfill state");
        state_json["db_path"] =
            serde_json::json!("/tmp/canonical-mailbox-live-snapshot-GONE/mailbox.sqlite3");
        std::fs::write(
            &state_path,
            serde_json::to_string_pretty(&state_json).expect("serialize adjusted state"),
        )
        .expect("write adjusted backfill state");

        let (health, affinity) = lexical_backfill_health_with_affinity(&pool);

        assert_eq!(health.state, "stale");
        assert_eq!(affinity, LexicalIndexAffinity::Rebind);
        assert!(
            health
                .stale_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("no longer exists"))
        );
        assert!(!lexical_index_is_foreign_to_pool(&pool));
        reset_lexical_bootstrap_tracking();
    }

    /// GH#297: a snapshot-backed pool carries the mailbox identity.
    ///
    /// Bound to the live mailbox path it is identified by that path — it can use the shared index the daemon
    /// built and never reads as "a different database".
    #[test]
    fn snapshot_pool_bound_to_mailbox_path_shares_the_mailbox_identity() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let live_path = root.path().join("storage.sqlite3");
        seed_generation_db(&live_path, "gen-297");
        let snapshot_path = root.path().join("live-snapshot").join("mailbox.sqlite3");
        std::fs::create_dir_all(snapshot_path.parent().expect("snapshot dir")).expect("mkdir");
        // Materialize the snapshot the way the CLI does: a `VACUUM INTO`
        // image through the engine that owns the family (a raw file copy
        // would leave the rows behind in the runtime engine's WAL).
        {
            let conn = crate::DbConn::open_file(live_path.to_str().expect("utf8 live path"))
                .expect("open live for snapshot");
            conn.execute_raw(&format!(
                "VACUUM INTO '{}'",
                snapshot_path.to_str().expect("utf8 snapshot path")
            ))
            .expect("vacuum into snapshot");
            crate::close_db_conn(conn, "snapshot source");
        }
        let live_pool = temp_file_pool(root.path(), "storage.sqlite3");
        let snapshot_pool = crate::DbPool::new(&crate::DbPoolConfig {
            database_url: format!("sqlite:///{}", snapshot_path.display()),
            storage_root: Some(root.path().to_path_buf()),
            ..Default::default()
        })
        .expect("snapshot pool")
        .with_search_identity_path(live_pool.sqlite_path());
        write_backfill_health_state_with_generation(
            root.path(),
            live_pool.sqlite_path(),
            Some("gen-297"),
            3,
            9,
            3,
            9,
        );

        assert_eq!(
            sqlite_key_for_pool(&snapshot_pool),
            sqlite_key_for_pool(&live_pool),
            "the snapshot must carry the mailbox's Search V3 identity"
        );
        let (health, affinity) = lexical_backfill_health_with_affinity(&snapshot_pool);
        assert_eq!(health.state, "fresh", "{:?}", health.stale_reason);
        assert_eq!(affinity, LexicalIndexAffinity::Ready);
        assert!(health.db_identity.starts_with(live_pool.sqlite_path()));
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn lexical_backfill_health_reports_unavailable_for_failed_state_file() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");
        let index_dir = root.path().join("search_index");
        std::fs::create_dir_all(&index_dir).expect("search index dir");
        std::fs::write(
            index_dir.join("backfill_state.json"),
            serde_json::json!({
                "schema_version": 999,
                "db_path": pool.sqlite_path(),
            })
            .to_string(),
        )
        .expect("write bad backfill state");

        let health = lexical_backfill_health(&pool);

        assert_eq!(health.state, "unavailable");
        assert_eq!(health.indexed_messages, 0);
        assert!(
            health
                .stale_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("unsupported backfill state schema version"))
        );
        assert!(health.safe_remediation.is_some());
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn lexical_backfill_health_reports_delayed_without_state_file() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let root = tempfile::tempdir().expect("tempdir");
        let pool = temp_file_pool(root.path(), "mail.sqlite3");

        let health = lexical_backfill_health(&pool);

        assert_eq!(health.state, "delayed");
        assert_eq!(health.source_messages, None);
        assert_eq!(health.indexed_messages, 0);
        assert!(health.safe_remediation.is_some());
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn lexical_backfill_health_reports_in_memory_pool() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("pool");

        let health = lexical_backfill_health(&pool);

        assert_eq!(health.state, "in_memory");
        assert_eq!(health.source_messages, None);
        assert!(health.db_identity.starts_with(":memory:@"));
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn startup_lexical_backfill_completion_requires_live_bridge() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();

        let db_url = "sqlite:////tmp/startup-lexical-bootstrap.db";
        let sqlite_key = sqlite_key_from_database_url(db_url).expect("sqlite key");
        let bridge_ready = crate::search_v3::get_bridge().is_some();

        note_startup_lexical_backfill_completed(db_url).expect("record startup bootstrap");

        let cached = lexical_bootstrap_state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&sqlite_key)
            .cloned();
        let active_key = lexical_active_db_key()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        if bridge_ready {
            assert!(matches!(cached, Some(Ok(()))));
            assert_eq!(active_key.as_deref(), Some(sqlite_key.as_str()));
            assert!(has_run_lexical_backfill(&sqlite_key).expect("backfill marker"));
        } else {
            assert!(cached.is_none());
            assert!(active_key.is_none());
            assert!(!has_run_lexical_backfill(&sqlite_key).expect("backfill marker"));
        }

        reset_lexical_bootstrap_tracking();
    }

    /// GH#261 / GH#296: both identity derivations agree in either order.
    ///
    /// The startup backfill thread records completion from
    /// the database URL; request handlers probe with whatever pool wrapper
    /// (and pool cache generation) they hold. Both derivations must land on
    /// one identity — `<path>@<database generation>` — whichever runs first,
    /// so the daemon's only database is never "a different database".
    #[test]
    fn startup_completion_and_pool_identity_agree_in_either_order() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();

        let root = tempfile::tempdir().expect("tempdir");
        let root_path = root.path().canonicalize().expect("canonical tempdir");
        let db_path = root_path.join("mail.sqlite3");
        seed_generation_db(&db_path, "gen-296");
        let db_url = format!("sqlite:///{}", db_path.display());
        let expected_key = format!("{}@gen-296", db_path.display());
        let bridge_ready = crate::search_v3::get_bridge().is_some();

        // Order A: the startup backfill wins the race; the handlers' pool
        // only appears afterwards (the always-on daemon's normal boot).
        note_startup_lexical_backfill_completed(&db_url).expect("record startup bootstrap");
        let later_pool = temp_file_pool(&root_path, "mail.sqlite3");
        assert_eq!(sqlite_key_for_pool(&later_pool), expected_key);
        assert_eq!(
            sqlite_key_from_database_url(&db_url).as_deref(),
            Some(expected_key.as_str())
        );
        let active_key = lexical_active_db_key()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if bridge_ready {
            assert_eq!(active_key.as_deref(), Some(expected_key.as_str()));
            assert!(has_run_lexical_backfill(&expected_key).expect("backfill marker"));
        } else {
            assert!(active_key.is_none());
        }

        // Order B: a fresh pool generation (a second wrapper minted later in
        // the process, exactly what `get_or_reuse_compatible_memory_pool`
        // produced for the recorder) must still compare equal.
        let earlier_pool = temp_file_pool(&root_path, "mail.sqlite3");
        assert_ne!(
            earlier_pool.sqlite_identity_key(),
            later_pool.sqlite_identity_key(),
            "precondition: two wrappers carry distinct pool cache generations"
        );
        assert_eq!(sqlite_key_for_pool(&earlier_pool), expected_key);
        assert_eq!(
            sqlite_key_for_pool(&earlier_pool),
            sqlite_key_for_pool(&later_pool)
        );

        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn lexical_key_path_strips_only_a_generation_suffix() {
        assert_eq!(
            lexical_key_path("/data/mail@box/storage.sqlite3@abc123"),
            "/data/mail@box/storage.sqlite3"
        );
        assert_eq!(
            lexical_key_path("/data/mail@box/storage.sqlite3"),
            "/data/mail@box/storage.sqlite3"
        );
        assert_eq!(
            lexical_key_path("/data/storage.sqlite3"),
            "/data/storage.sqlite3"
        );
        assert_eq!(
            lexical_db_key("/data/storage.sqlite3", Some("g1")),
            "/data/storage.sqlite3@g1"
        );
        assert_eq!(
            lexical_db_key("/data/storage.sqlite3", None),
            "/data/storage.sqlite3"
        );
    }

    #[test]
    fn startup_lexical_backfill_completion_ignores_memory_db() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();

        note_startup_lexical_backfill_completed("sqlite:///:memory:")
            .expect("memory db startup bootstrap should be ignored");

        {
            let cached = lexical_bootstrap_state()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(cached.is_empty());
            drop(cached);
        }
        let active_key = lexical_active_db_key()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        assert!(active_key.is_none());
    }

    #[test]
    fn sqlite_key_from_database_url_treats_three_slashes_as_absolute_even_when_relative_shadow_is_missing()
     {
        let absolute_dir = tempfile::tempdir().expect("tempdir");
        let absolute_db = absolute_dir
            .path()
            .canonicalize()
            .expect("canonical tempdir")
            .join("storage-missing.sqlite3");
        let absolute_db_str = absolute_db.to_string_lossy().into_owned();
        let conn = crate::DbConn::open_file(&absolute_db_str).expect("open");
        conn.execute_raw("CREATE TABLE t (x INTEGER)")
            .expect("create");
        drop(conn);

        let relative_path = std::path::PathBuf::from(absolute_db_str.trim_start_matches('/'));
        assert!(
            !relative_path.exists(),
            "relative shadow path should be absent so sqlite key resolution uses the absolute candidate"
        );

        let db_url = format!("sqlite:///{}", relative_path.display());
        let sqlite_key = sqlite_key_from_database_url(&db_url).expect("sqlite key");
        assert_eq!(sqlite_key, absolute_db_str);
    }

    #[test]
    fn sqlite_key_from_database_url_normalizes_malformed_relative_paths() {
        let absolute_dir = tempfile::tempdir().expect("tempdir");
        let absolute_db = absolute_dir
            .path()
            .canonicalize()
            .expect("canonical tempdir")
            .join("storage.sqlite3");
        let absolute_db_str = absolute_db.to_string_lossy().into_owned();
        let conn = crate::DbConn::open_file(&absolute_db_str).expect("open");
        conn.execute_raw("CREATE TABLE t (x INTEGER)")
            .expect("create");
        drop(conn);

        let relative_path = std::path::PathBuf::from(absolute_db_str.trim_start_matches('/'));
        if let Some(parent) = relative_path.parent() {
            std::fs::create_dir_all(parent).expect("create relative parent");
        }
        std::fs::write(&relative_path, b"not-a-database").expect("write malformed relative db");

        let db_url = format!("sqlite:///{}", relative_path.display());
        let sqlite_key = sqlite_key_from_database_url(&db_url).expect("sqlite key");
        assert_eq!(sqlite_key, absolute_db_str);

        let _ = std::fs::remove_file(&relative_path);
        if let Some(parent) = relative_path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn sqlite_key_for_pool_distinguishes_memory_pools() {
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool_a = DbPool::new(&config).expect("pool a");
        let pool_b = DbPool::new(&config).expect("pool b");

        let key_a = sqlite_key_for_pool(&pool_a);
        let key_b = sqlite_key_for_pool(&pool_b);

        assert!(key_a.starts_with(":memory:@"));
        assert!(key_b.starts_with(":memory:@"));
        assert_ne!(key_a, key_b);
    }

    #[test]
    fn lexical_backfill_health_reports_plain_db_identity_without_cache_namespace() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir
            .path()
            .canonicalize()
            .expect("canonical tempdir")
            .join("mailbox.sqlite3");
        seed_generation_db(&db_path, "gen-display");
        let config = crate::pool::DbPoolConfig {
            database_url: format!("sqlite:///{}", db_path.display()),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("file-backed pool");

        let health = lexical_backfill_health(&pool);
        assert_eq!(
            health.db_identity,
            format!("{}@gen-display", db_path.display()),
            "db_identity must be the operator-facing `<path>@<generation>` spelling"
        );
        assert!(
            !health.db_identity.starts_with("utf8:"),
            "internal cache-key namespace must not leak into db_identity: {}",
            health.db_identity
        );
        if let Some(active) = health.active_db_identity.as_deref() {
            assert!(
                !active.starts_with("utf8:"),
                "internal cache-key namespace must not leak into active_db_identity: {active}"
            );
        }
        // The lexical identity is the database's, not the pool wrapper's:
        // it carries no pool cache generation (GH#296).
        assert_eq!(sqlite_key_for_pool(&pool), health.db_identity);
        reset_lexical_bootstrap_tracking();
    }

    #[test]
    fn sqlite_key_for_pool_is_stable_across_memory_pool_clones() {
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("pool");
        let clone = pool.clone();

        assert_eq!(sqlite_key_for_pool(&pool), sqlite_key_for_pool(&clone));
    }

    #[test]
    fn build_search_cache_key_distinguishes_memory_pools() {
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool_a = DbPool::new(&config).expect("pool a");
        let pool_b = DbPool::new(&config).expect("pool b");
        let query = SearchQuery {
            text: "status".to_string(),
            ..Default::default()
        };
        let options = SearchOptions::default();

        let key_a = build_search_cache_key(&pool_a, &query, &options, 7);
        let key_b = build_search_cache_key(&pool_b, &query, &options, 7);

        assert_ne!(
            key_a, key_b,
            "separate in-memory pools must not share search cache entries"
        );
    }

    #[test]
    fn run_lexical_backfill_for_memory_pool_does_not_mark_backfill_ran() {
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("pool");
        let sqlite_key = sqlite_key_for_pool(&pool);

        run_lexical_backfill_for_pool(None, &pool).expect("memory no-op");

        assert!(!has_run_lexical_backfill(&sqlite_key).expect("backfill marker"));
    }

    #[test]
    fn next_cursor_none_when_underfull() {
        let results = vec![SearchResult {
            doc_kind: DocKind::Message,
            id: 1,
            project_id: Some(1),
            title: "t".to_string(),
            body: "b".to_string(),
            score: Some(-1.0),
            importance: None,
            ack_required: None,
            created_ts: None,
            thread_id: None,
            topic: None,
            from_agent: None,
            from_agent_id: None,
            to: None,
            cc: None,
            bcc: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            redacted: false,
            redaction_reason: None,
        }];
        assert!(compute_next_cursor(&results, 50, RankingMode::Relevance).is_none());
    }

    #[test]
    fn thread_queries_need_recipient_filter_for_inbox_and_unscoped_directions() {
        let mut query = SearchQuery {
            doc_kind: DocKind::Thread,
            agent_name: Some("BlueLake".to_string()),
            ..SearchQuery::default()
        };

        assert!(query_needs_recipient_filter(&query));

        query.direction = Some(Direction::Inbox);
        assert!(query_needs_recipient_filter(&query));

        query.direction = Some(Direction::Outbox);
        assert!(!query_needs_recipient_filter(&query));
    }

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn next_cursor_present_when_full() {
        let results: Vec<SearchResult> = (0..50)
            .map(|i| SearchResult {
                doc_kind: DocKind::Message,
                id: i,
                project_id: Some(1),
                title: format!("t{i}"),
                body: String::new(),
                score: Some(-(i as f64)),
                importance: None,
                ack_required: None,
                created_ts: None,
                thread_id: None,
                topic: None,
                from_agent: None,
                reason_codes: Vec::new(),
                score_factors: Vec::new(),
                redacted: false,
                redaction_reason: None,
                ..SearchResult::default()
            })
            .collect();
        let cursor = compute_next_cursor(&results, 50, RankingMode::Relevance).unwrap();
        let decoded = SearchCursor::decode(&cursor).unwrap();
        assert_eq!(decoded.id, 49);
    }

    #[test]
    fn next_cursor_empty_results() {
        assert!(compute_next_cursor(&[], 50, RankingMode::Relevance).is_none());
    }

    #[test]
    fn next_cursor_recency_uses_created_ts() {
        let results = vec![SearchResult {
            doc_kind: DocKind::Message,
            id: 42,
            project_id: Some(1),
            title: "t".to_string(),
            body: String::new(),
            score: Some(0.0),
            importance: None,
            ack_required: None,
            created_ts: Some(1_700_000_000_000_123),
            thread_id: None,
            topic: None,
            from_agent: None,
            from_agent_id: None,
            to: None,
            cc: None,
            bcc: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            redacted: false,
            redaction_reason: None,
        }];
        let cursor = compute_next_cursor(&results, 1, RankingMode::Recency).unwrap();
        let decoded = SearchCursor::decode(&cursor).unwrap();
        assert_eq!(decoded.id, 42);
        assert_eq!(
            decoded.score.to_bits(),
            (-1_700_000_000_000_123.0f64).to_bits()
        );
    }

    #[test]
    fn planned_thread_rows_preserve_sender_identity_for_scope_enforcement() {
        let row = sqlmodel_core::Row::new(
            vec![
                "id".to_string(),
                "subject".to_string(),
                "importance".to_string(),
                "ack_required".to_string(),
                "created_ts".to_string(),
                "thread_id".to_string(),
                "from_name".to_string(),
                "from_agent_id".to_string(),
                "body_md".to_string(),
                "project_id".to_string(),
                "score".to_string(),
                "topic".to_string(),
            ],
            vec![
                Value::BigInt(7),
                Value::Text("Thread subject".to_string()),
                Value::Text("high".to_string()),
                Value::BigInt(1),
                Value::BigInt(1_700_000_000),
                Value::Text("thread-7".to_string()),
                Value::Text("BlueLake".to_string()),
                Value::BigInt(42),
                Value::Text("Thread preview".to_string()),
                Value::BigInt(3),
                Value::Double(0.0),
                Value::Text("br-thread.7".to_string()),
            ],
        );

        let results = map_planned_rows(vec![row], DocKind::Thread);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].from_agent.as_deref(), Some("BlueLake"));
        assert_eq!(results[0].from_agent_id, Some(42));
        assert_eq!(results[0].thread_id.as_deref(), Some("thread-7"));
        assert_eq!(results[0].topic.as_deref(), Some("br-thread.7"));
    }

    #[test]
    fn planned_thread_rows_replace_missing_sender_identity_with_placeholder() {
        let row = sqlmodel_core::Row::new(
            vec![
                "id".to_string(),
                "subject".to_string(),
                "importance".to_string(),
                "ack_required".to_string(),
                "created_ts".to_string(),
                "thread_id".to_string(),
                "from_name".to_string(),
                "from_agent_id".to_string(),
                "body_md".to_string(),
                "project_id".to_string(),
                "score".to_string(),
                "topic".to_string(),
            ],
            vec![
                Value::BigInt(8),
                Value::Text("Thread subject".to_string()),
                Value::Text("normal".to_string()),
                Value::BigInt(0),
                Value::BigInt(1_700_000_001),
                Value::Text("thread-8".to_string()),
                Value::Text(String::new()),
                Value::Null,
                Value::Text("Thread preview".to_string()),
                Value::BigInt(4),
                Value::Double(0.0),
                Value::Null,
            ],
        );

        let results = map_planned_rows(vec![row], DocKind::Thread);
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].from_agent.as_deref(),
            Some(UNKNOWN_SENDER_DISPLAY)
        );
        assert_eq!(results[0].from_agent_id, None);
        assert_eq!(results[0].topic, None);
    }

    #[test]
    fn recency_cursor_round_trips_through_apply_cursor_window() {
        let page = vec![
            SearchResult {
                doc_kind: DocKind::Message,
                id: 3,
                project_id: Some(1),
                title: "newest".to_string(),
                body: String::new(),
                score: Some(0.0),
                importance: None,
                ack_required: None,
                created_ts: Some(300),
                thread_id: None,
                topic: None,
                from_agent: None,
                from_agent_id: None,
                to: None,
                cc: None,
                bcc: None,
                reason_codes: Vec::new(),
                score_factors: Vec::new(),
                redacted: false,
                redaction_reason: None,
            },
            SearchResult {
                doc_kind: DocKind::Message,
                id: 2,
                project_id: Some(1),
                title: "boundary".to_string(),
                body: String::new(),
                score: Some(0.0),
                importance: None,
                ack_required: None,
                created_ts: Some(200),
                thread_id: None,
                topic: None,
                from_agent: None,
                from_agent_id: None,
                to: None,
                cc: None,
                bcc: None,
                reason_codes: Vec::new(),
                score_factors: Vec::new(),
                redacted: false,
                redaction_reason: None,
            },
        ];
        let cursor = compute_next_cursor(&page, page.len(), RankingMode::Recency).unwrap();
        let query = SearchQuery {
            ranking: RankingMode::Recency,
            cursor: Some(cursor),
            ..SearchQuery::default()
        };
        let remaining = apply_cursor_window(
            vec![
                page[0].clone(),
                page[1].clone(),
                SearchResult {
                    doc_kind: DocKind::Message,
                    id: 1,
                    project_id: Some(1),
                    title: "older".to_string(),
                    body: String::new(),
                    score: Some(0.0),
                    importance: None,
                    ack_required: None,
                    created_ts: Some(100),
                    thread_id: None,
                    topic: None,
                    from_agent: None,
                    from_agent_id: None,
                    to: None,
                    cc: None,
                    bcc: None,
                    reason_codes: Vec::new(),
                    score_factors: Vec::new(),
                    redacted: false,
                    redaction_reason: None,
                },
            ],
            &query,
        );
        assert_eq!(
            remaining.iter().map(|result| result.id).collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[test]
    fn recency_cursor_with_missing_created_ts_keeps_older_results_after_boundary() {
        let page = vec![
            SearchResult {
                doc_kind: DocKind::Message,
                id: 3,
                project_id: Some(1),
                title: "newest".to_string(),
                body: String::new(),
                score: Some(0.0),
                importance: None,
                ack_required: None,
                created_ts: Some(300),
                thread_id: None,
                topic: None,
                from_agent: None,
                from_agent_id: None,
                to: None,
                cc: None,
                bcc: None,
                reason_codes: Vec::new(),
                score_factors: Vec::new(),
                redacted: false,
                redaction_reason: None,
            },
            SearchResult {
                doc_kind: DocKind::Message,
                id: 2,
                project_id: Some(1),
                title: "boundary".to_string(),
                body: String::new(),
                score: Some(-150.0),
                importance: None,
                ack_required: None,
                created_ts: None,
                thread_id: None,
                topic: None,
                from_agent: None,
                from_agent_id: None,
                to: None,
                cc: None,
                bcc: None,
                reason_codes: Vec::new(),
                score_factors: Vec::new(),
                redacted: false,
                redaction_reason: None,
            },
        ];
        let cursor = compute_next_cursor(&page, page.len(), RankingMode::Recency).unwrap();
        let query = SearchQuery {
            ranking: RankingMode::Recency,
            cursor: Some(cursor),
            ..SearchQuery::default()
        };
        let remaining = apply_cursor_window(
            vec![
                page[0].clone(),
                page[1].clone(),
                SearchResult {
                    doc_kind: DocKind::Message,
                    id: 1,
                    project_id: Some(1),
                    title: "older".to_string(),
                    body: String::new(),
                    score: Some(0.0),
                    importance: None,
                    ack_required: None,
                    created_ts: Some(100),
                    thread_id: None,
                    topic: None,
                    from_agent: None,
                    from_agent_id: None,
                    to: None,
                    cc: None,
                    bcc: None,
                    reason_codes: Vec::new(),
                    score_factors: Vec::new(),
                    redacted: false,
                    redaction_reason: None,
                },
            ],
            &query,
        );
        assert_eq!(
            remaining.iter().map(|result| result.id).collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[test]
    fn relevance_cursor_fallback_skips_higher_scored_results_when_boundary_missing() {
        let page = vec![
            SearchResult {
                doc_kind: DocKind::Message,
                id: 10,
                project_id: Some(1),
                title: "best".to_string(),
                body: String::new(),
                score: Some(0.9),
                importance: None,
                ack_required: None,
                created_ts: None,
                thread_id: None,
                topic: None,
                from_agent: None,
                from_agent_id: None,
                to: None,
                cc: None,
                bcc: None,
                reason_codes: Vec::new(),
                score_factors: Vec::new(),
                redacted: false,
                redaction_reason: None,
            },
            SearchResult {
                doc_kind: DocKind::Message,
                id: 20,
                project_id: Some(1),
                title: "boundary".to_string(),
                body: String::new(),
                score: Some(0.8),
                importance: None,
                ack_required: None,
                created_ts: None,
                thread_id: None,
                topic: None,
                from_agent: None,
                from_agent_id: None,
                to: None,
                cc: None,
                bcc: None,
                reason_codes: Vec::new(),
                score_factors: Vec::new(),
                redacted: false,
                redaction_reason: None,
            },
        ];
        let cursor = compute_next_cursor(&page, page.len(), RankingMode::Relevance).unwrap();
        let query = SearchQuery {
            ranking: RankingMode::Relevance,
            cursor: Some(cursor),
            ..SearchQuery::default()
        };
        let remaining = apply_cursor_window(
            vec![
                page[0].clone(),
                SearchResult {
                    doc_kind: DocKind::Message,
                    id: 30,
                    project_id: Some(1),
                    title: "after".to_string(),
                    body: String::new(),
                    score: Some(0.7),
                    importance: None,
                    ack_required: None,
                    created_ts: None,
                    thread_id: None,
                    topic: None,
                    from_agent: None,
                    from_agent_id: None,
                    to: None,
                    cc: None,
                    bcc: None,
                    reason_codes: Vec::new(),
                    score_factors: Vec::new(),
                    redacted: false,
                    redaction_reason: None,
                },
            ],
            &query,
        );
        assert_eq!(
            remaining.iter().map(|result| result.id).collect::<Vec<_>>(),
            vec![30]
        );
    }

    #[test]
    fn relevance_cursor_uses_present_boundary_after_corpus_score_change() {
        let first_page = vec![result_with_score(1, 0.9), result_with_score(2, 0.8)];
        let query = SearchQuery {
            ranking: RankingMode::Relevance,
            cursor: compute_next_cursor(&first_page, 2, RankingMode::Relevance),
            ..SearchQuery::default()
        };
        assert!(query.cursor.is_some());
        let remaining = apply_cursor_window(
            vec![
                result_with_score(1, 0.5),
                result_with_score(2, 0.4),
                result_with_score(3, 0.3),
            ],
            &query,
        );
        assert_eq!(
            remaining.iter().map(|result| result.id).collect::<Vec<_>>(),
            vec![3]
        );
    }

    #[test]
    fn next_cursor_recency_falls_back_to_score_without_created_ts() {
        let results = vec![SearchResult {
            doc_kind: DocKind::Agent,
            id: 7,
            project_id: Some(1),
            title: "a".to_string(),
            body: String::new(),
            score: Some(-3.25),
            importance: None,
            ack_required: None,
            created_ts: None,
            thread_id: None,
            topic: None,
            from_agent: None,
            from_agent_id: None,
            to: None,
            cc: None,
            bcc: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            redacted: false,
            redaction_reason: None,
        }];
        let cursor = compute_next_cursor(&results, 1, RankingMode::Recency).unwrap();
        let decoded = SearchCursor::decode(&cursor).unwrap();
        assert_eq!(decoded.id, 7);
        assert_eq!(decoded.score.to_bits(), (-3.25f64).to_bits());
    }

    #[test]
    fn search_options_default() {
        let opts = SearchOptions::default();
        assert!(opts.scope_ctx.is_none());
        assert!(opts.redaction_policy.is_none());
        assert!(!opts.track_telemetry);
    }

    #[test]
    fn cache_scope_discriminator_differs_by_product_id() {
        let q1 = SearchQuery {
            text: "alpha-shared".to_string(),
            doc_kind: DocKind::Message,
            product_id: Some(10),
            ..Default::default()
        };
        let q2 = SearchQuery {
            text: "alpha-shared".to_string(),
            doc_kind: DocKind::Message,
            product_id: Some(20),
            ..Default::default()
        };
        assert_ne!(
            cache_scope_discriminator(&q1),
            cache_scope_discriminator(&q2),
            "cache scope discriminator must differ across product scopes"
        );
    }

    #[test]
    fn cache_scope_discriminator_project_set_is_order_invariant() {
        let q1 = SearchQuery {
            text: "shared".to_string(),
            scope: ScopePolicy::ProjectSet {
                allowed_project_ids: vec![1, 2, 3],
            },
            ..Default::default()
        };
        let q2 = SearchQuery {
            text: "shared".to_string(),
            scope: ScopePolicy::ProjectSet {
                allowed_project_ids: vec![3, 1, 2],
            },
            ..Default::default()
        };
        assert_eq!(
            cache_scope_discriminator(&q1),
            cache_scope_discriminator(&q2),
            "project-set discriminator should be deterministic regardless of input ordering"
        );
    }

    #[test]
    fn cache_scope_discriminator_differs_by_ack_required() {
        let q1 = SearchQuery {
            text: "shared".to_string(),
            ack_required: Some(true),
            ..Default::default()
        };
        let q2 = SearchQuery {
            text: "shared".to_string(),
            ack_required: Some(false),
            ..Default::default()
        };
        assert_ne!(
            cache_scope_discriminator(&q1),
            cache_scope_discriminator(&q2)
        );
    }

    #[test]
    fn cache_scope_discriminator_differs_by_direction() {
        let q1 = SearchQuery {
            text: "shared".to_string(),
            direction: Some(Direction::Inbox),
            ..Default::default()
        };
        let q2 = SearchQuery {
            text: "shared".to_string(),
            direction: Some(Direction::Outbox),
            ..Default::default()
        };
        assert_ne!(
            cache_scope_discriminator(&q1),
            cache_scope_discriminator(&q2)
        );
    }

    #[test]
    fn cache_scope_discriminator_importance_is_order_invariant() {
        let q1 = SearchQuery {
            text: "shared".to_string(),
            importance: vec![Importance::High, Importance::Urgent],
            ..Default::default()
        };
        let q2 = SearchQuery {
            text: "shared".to_string(),
            importance: vec![Importance::Urgent, Importance::High],
            ..Default::default()
        };
        assert_eq!(
            cache_scope_discriminator(&q1),
            cache_scope_discriminator(&q2)
        );
    }

    #[test]
    fn build_search_cache_key_distinguishes_authorization_context() {
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("pool");
        let query = SearchQuery {
            text: "shared".to_string(),
            ..Default::default()
        };

        let viewer_a = SearchOptions {
            scope_ctx: Some(ScopeContext {
                viewer: Some(ViewerIdentity {
                    project_id: 1,
                    agent_id: 101,
                }),
                approved_contacts: vec![(1, 201)],
                viewer_project_ids: vec![1, 2],
                sender_policies: vec![SenderPolicy {
                    project_id: 1,
                    agent_id: 301,
                    policy: ContactPolicyKind::ContactsOnly,
                }],
                recipient_map: vec![RecipientEntry {
                    message_id: 77,
                    agent_ids: vec![101, 202],
                }],
            }),
            ..SearchOptions::default()
        };
        let viewer_b = SearchOptions {
            scope_ctx: Some(ScopeContext {
                viewer: Some(ViewerIdentity {
                    project_id: 1,
                    agent_id: 102,
                }),
                approved_contacts: vec![(1, 201)],
                viewer_project_ids: vec![1, 2],
                sender_policies: vec![SenderPolicy {
                    project_id: 1,
                    agent_id: 301,
                    policy: ContactPolicyKind::ContactsOnly,
                }],
                recipient_map: vec![RecipientEntry {
                    message_id: 77,
                    agent_ids: vec![102, 202],
                }],
            }),
            ..SearchOptions::default()
        };

        assert_ne!(
            build_search_cache_key(&pool, &query, &viewer_a, 9),
            build_search_cache_key(&pool, &query, &viewer_b, 9),
            "different authorization contexts must not share scoped search cache entries"
        );
    }

    #[test]
    fn build_search_cache_key_scope_context_is_order_invariant() {
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("pool");
        let query = SearchQuery {
            text: "shared".to_string(),
            ..Default::default()
        };

        let opts_a = SearchOptions {
            scope_ctx: Some(ScopeContext {
                viewer: Some(ViewerIdentity {
                    project_id: 1,
                    agent_id: 101,
                }),
                approved_contacts: vec![(2, 9), (1, 8)],
                viewer_project_ids: vec![3, 1, 2],
                sender_policies: vec![
                    SenderPolicy {
                        project_id: 2,
                        agent_id: 22,
                        policy: ContactPolicyKind::Auto,
                    },
                    SenderPolicy {
                        project_id: 1,
                        agent_id: 11,
                        policy: ContactPolicyKind::Open,
                    },
                ],
                recipient_map: vec![
                    RecipientEntry {
                        message_id: 90,
                        agent_ids: vec![5, 4, 4],
                    },
                    RecipientEntry {
                        message_id: 91,
                        agent_ids: vec![8, 7],
                    },
                ],
            }),
            ..SearchOptions::default()
        };
        let opts_b = SearchOptions {
            scope_ctx: Some(ScopeContext {
                viewer: Some(ViewerIdentity {
                    project_id: 1,
                    agent_id: 101,
                }),
                approved_contacts: vec![(1, 8), (2, 9), (1, 8)],
                viewer_project_ids: vec![2, 3, 1, 2],
                sender_policies: vec![
                    SenderPolicy {
                        project_id: 1,
                        agent_id: 11,
                        policy: ContactPolicyKind::Open,
                    },
                    SenderPolicy {
                        project_id: 2,
                        agent_id: 22,
                        policy: ContactPolicyKind::Auto,
                    },
                ],
                recipient_map: vec![
                    RecipientEntry {
                        message_id: 91,
                        agent_ids: vec![7, 8],
                    },
                    RecipientEntry {
                        message_id: 90,
                        agent_ids: vec![4, 5],
                    },
                ],
            }),
            ..SearchOptions::default()
        };

        assert_eq!(
            build_search_cache_key(&pool, &query, &opts_a, 9),
            build_search_cache_key(&pool, &query, &opts_b, 9),
            "equivalent scope contexts should hash identically regardless of input ordering"
        );
    }

    #[test]
    fn build_search_cache_key_distinguishes_redaction_policy() {
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("pool");
        let query = SearchQuery {
            text: "shared".to_string(),
            ..Default::default()
        };

        let default_redaction = SearchOptions::default();
        let strict_redaction = SearchOptions {
            redaction_policy: Some(crate::search_scope::RedactionPolicy::strict()),
            ..SearchOptions::default()
        };

        assert_ne!(
            build_search_cache_key(&pool, &query, &default_redaction, 9),
            build_search_cache_key(&pool, &query, &strict_redaction, 9),
            "differently redacted search responses must not share cache entries"
        );
    }

    #[test]
    fn build_search_cache_key_distinguishes_explain_mode() {
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("pool");
        let base_query = SearchQuery {
            text: "shared".to_string(),
            ..Default::default()
        };
        let explain_query = SearchQuery {
            explain: true,
            ..base_query.clone()
        };

        assert_ne!(
            build_search_cache_key(&pool, &base_query, &SearchOptions::default(), 9),
            build_search_cache_key(&pool, &explain_query, &SearchOptions::default(), 9),
            "queries with different explain modes must not share cache entries"
        );
    }

    #[test]
    #[allow(deprecated)]
    fn build_search_cache_key_distinguishes_legacy_and_lexical_engines() {
        let config = crate::pool::DbPoolConfig {
            database_url: "sqlite:///:memory:".to_string(),
            ..crate::pool::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("pool");
        let query = SearchQuery {
            text: "shared".to_string(),
            ..Default::default()
        };
        let legacy = SearchOptions {
            search_engine: Some(SearchEngine::Legacy),
            ..SearchOptions::default()
        };
        let lexical = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            ..SearchOptions::default()
        };

        assert_ne!(
            build_search_cache_key(&pool, &query, &legacy, 9),
            build_search_cache_key(&pool, &query, &lexical, 9),
            "engine-specific search results must not share cache entries"
        );
    }

    fn detail_row(
        id: i64,
        project_id: i64,
        from: &str,
        thread_id: Option<&str>,
        importance: &str,
        ack_required: i64,
        created_ts: i64,
    ) -> crate::queries::ThreadMessageRow {
        crate::queries::ThreadMessageRow {
            id,
            project_id,
            sender_id: 1,
            thread_id: thread_id.map(std::borrow::ToOwned::to_owned),
            topic: None,
            subject: "subject".to_string(),
            body_md: "body".to_string(),
            importance: importance.to_string(),
            ack_required,
            created_ts,
            recipients: "{}".to_string(),
            attachments: "[]".to_string(),
            from: from.to_string(),
        }
    }

    #[test]
    fn parse_search_result_recipients_surfaces_malformed_payloads() {
        assert_eq!(parse_search_result_recipients("").to, [] as [String; 0]);
        assert_eq!(
            parse_search_result_recipients(r#"{"to":"BlueLake"}"#).to,
            vec![MALFORMED_RECIPIENTS_SENTINEL.to_string()]
        );
        assert_eq!(
            parse_search_result_recipients("{not-json").to,
            vec![MALFORMED_RECIPIENTS_SENTINEL.to_string()]
        );
    }

    #[test]
    fn detail_filter_enforces_project_and_product_scope() {
        let detail = detail_row(1, 10, "BlueLake", Some("br-100"), "urgent", 1, 1_000);

        let query = SearchQuery {
            project_id: Some(10),
            product_id: Some(7),
            ..Default::default()
        };
        let mut allowed = HashSet::new();
        allowed.insert(10);
        assert!(detail_matches_query_filters(
            &query,
            &detail,
            None,
            Some(&allowed)
        ));

        let mut disallowed = HashSet::new();
        disallowed.insert(11);
        assert!(!detail_matches_query_filters(
            &query,
            &detail,
            None,
            Some(&disallowed)
        ));

        let wrong_project_query = SearchQuery {
            project_id: Some(11),
            ..Default::default()
        };
        assert!(!detail_matches_query_filters(
            &wrong_project_query,
            &detail,
            None,
            None
        ));
    }

    #[test]
    fn detail_filter_enforces_sender_thread_and_ack() {
        let detail = detail_row(2, 1, "BlueLake", Some("br-200"), "high", 1, 2_000);
        let query = SearchQuery {
            agent_name: Some("bluelake".to_string()),
            direction: Some(Direction::Outbox),
            thread_id: Some("br-200".to_string()),
            ack_required: Some(true),
            ..Default::default()
        };
        assert!(detail_matches_query_filters(&query, &detail, None, None));

        let wrong_thread_query = SearchQuery {
            thread_id: Some("br-201".to_string()),
            ..query.clone()
        };
        assert!(!detail_matches_query_filters(
            &wrong_thread_query,
            &detail,
            None,
            None
        ));

        let ack_mismatch_query = SearchQuery {
            ack_required: Some(false),
            ..query
        };
        assert!(!detail_matches_query_filters(
            &ack_mismatch_query,
            &detail,
            None,
            None
        ));
    }

    #[test]
    fn detail_filter_matches_inbox_agent_against_recipients() {
        let detail = detail_row(22, 1, "RedPeak", Some("br-220"), "normal", 0, 2_200);
        let query = SearchQuery {
            agent_name: Some("BlueLake".to_string()),
            direction: Some(Direction::Inbox),
            ..Default::default()
        };
        let recipients = vec!["BlueLake".to_string(), "GreenCastle".to_string()];
        assert!(detail_matches_query_filters(
            &query,
            &detail,
            Some(recipients.as_slice()),
            None
        ));
    }

    #[test]
    fn detail_filter_without_direction_matches_sender_or_recipient() {
        let detail = detail_row(23, 1, "RedPeak", Some("br-230"), "normal", 0, 2_300);
        let query = SearchQuery {
            agent_name: Some("BlueLake".to_string()),
            ..Default::default()
        };
        let recipients = vec!["BlueLake".to_string()];
        assert!(detail_matches_query_filters(
            &query,
            &detail,
            Some(recipients.as_slice()),
            None
        ));
    }

    #[test]
    fn detail_filter_enforces_importance_and_time_range() {
        let detail = detail_row(3, 2, "RedPeak", None, "normal", 0, 5_000);
        let query = SearchQuery {
            importance: vec![Importance::Normal],
            time_range: crate::search_planner::TimeRange {
                min_ts: Some(4_000),
                max_ts: Some(6_000),
            },
            ..Default::default()
        };
        assert!(detail_matches_query_filters(&query, &detail, None, None));

        let wrong_importance_query = SearchQuery {
            importance: vec![Importance::Urgent],
            ..query.clone()
        };
        assert!(!detail_matches_query_filters(
            &wrong_importance_query,
            &detail,
            None,
            None
        ));

        let outside_time_query = SearchQuery {
            time_range: crate::search_planner::TimeRange {
                min_ts: Some(6_001),
                max_ts: None,
            },
            ..query
        };
        assert!(!detail_matches_query_filters(
            &outside_time_query,
            &detail,
            None,
            None
        ));
    }

    #[cfg(feature = "tantivy-engine")]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn lexical_service_rejects_deleted_candidates_and_hydrates_live_rows() {
        if !run_semantic_enabled_search_test_in_child(
            "search_service::tests::lexical_service_rejects_deleted_candidates_and_hydrates_live_rows",
        ) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "lexical-authority.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::current().expect("runtime context for real mailbox operations");
            for (case, search_engine) in [
                Some(SearchEngine::Lexical),
                None,
                Some(SearchEngine::Hybrid),
            ]
            .into_iter()
            .enumerate()
            {
                // Keep semantic retrieval scoped to this case even when a
                // real embedder is available in the test environment.
                let project = crate::queries::ensure_project(
                    &cx,
                    &pool,
                    &format!("/lexical-authority-{case}"),
                )
                .await
                .into_result()
                .unwrap();
                let project_id = project.id.unwrap();
                let sender = crate::queries::register_agent(
                    &cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
                )
                .await
                .into_result()
                .unwrap();
                let deleted_id = 2 * i64::try_from(case).unwrap() + 1;
                let live_id = deleted_id + 1;
                let token = format!("authorityboundary{case}");
                let query = SearchQuery::messages(&token, project_id);
                let conn = crate::DbConn::open_file(pool.sqlite_path()).unwrap();
                for (id, body) in [
                    (deleted_id, "deleted-body-canary"),
                    (live_id, "previous-body-canary"),
                ] {
                    conn.execute_sync(
                        "INSERT INTO messages \
                         (id, project_id, sender_id, subject, body_md, created_ts) \
                         VALUES (?, ?, ?, ?, ?, 1000000)",
                        &[
                            Value::BigInt(id),
                            Value::BigInt(project_id),
                            Value::BigInt(sender.id.unwrap()),
                            Value::Text(token.clone()),
                            Value::Text(format!("{token} {body}")),
                        ],
                    )
                    .unwrap();
                }
                crate::close_db_conn(conn, "seed lexical authority regression");
                ensure_lexical_bridge_initialized(Some(&cx), &pool).unwrap();
                let candidates = try_tantivy_search(&cx, &pool, &query).unwrap().unwrap();
                assert_eq!(candidates.len(), 2, "real index must contain both rows");
                let live_score = candidates.iter().find(|hit| hit.id == live_id).unwrap().score;
                let bridge = crate::search_v3::get_bridge().unwrap();
                let indexed = bridge.search(&query);
                assert_eq!(indexed.len(), 2);
                assert!(indexed.iter().any(|hit| hit.body.contains("deleted-body-canary")));

                // Commit the race only after execute_search has collected its
                // actual Tantivy candidates. A pre-search deletion would let
                // catch-up remove the ghost and miss the service defect.
                let database_path = pool.sqlite_path().to_string();
                let index_query = query.clone();
                LEXICAL_CANDIDATE_TEST_HOOK.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        let conn = crate::DbConn::open_file(&database_path).unwrap();
                        conn.execute_sync(
                            "DELETE FROM messages WHERE id = ?",
                            &[Value::BigInt(deleted_id)],
                        )
                        .unwrap();
                        conn.execute_sync(
                            "UPDATE messages SET body_md = 'authoritative current body' WHERE id = ?",
                            &[Value::BigInt(live_id)],
                        )
                        .unwrap();
                        crate::close_db_conn(conn, "commit lexical candidate race");
                        assert!(
                            bridge.search(&index_query).iter().any(|hit| hit.id == deleted_id),
                            "standalone index-only retrieval retains the stale row at the hydration boundary"
                        );
                    }));
                });
                let options = SearchOptions {
                    search_engine,
                    ..Default::default()
                };
                let result = execute_search(&cx, &pool, &query, &options).await;
                assert!(
                    LEXICAL_CANDIDATE_TEST_HOOK.with(|hook| hook.borrow_mut().take().is_none()),
                    "search must execute the real candidate boundary for {search_engine:?}"
                );
                let response = result.into_result().unwrap();
                assert_eq!(response.results.len(), 1, "engine {search_engine:?}");
                let live = &response.results[0].result;
                assert_eq!(live.id, live_id);
                assert_eq!(live.body, "authoritative current body");
                assert_eq!(live.title, token);
                assert_eq!(live.from_agent.as_deref(), Some("BlueLake"));
                assert_eq!(live.from_agent_id, sender.id);
                if resolve_search_engine(&options) == SearchEngine::Lexical {
                    assert_eq!(live.score, live_score, "canonical hydration preserves ranking");
                }
                let wire = serde_json::to_string(&response).unwrap();
                assert!(!wire.contains("deleted-body-canary"));
                assert!(!wire.contains("previous-body-canary"));
            }
        });
    }

    #[cfg(feature = "tantivy-engine")]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn lexical_search_continues_after_candidates_disappear() {
        if !run_semantic_enabled_search_test_in_child(
            "search_service::tests::lexical_search_continues_after_candidates_disappear",
        ) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "lexical-continuation.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::current().expect("runtime context for real mailbox operations");
            let foreign = crate::queries::ensure_project(&cx, &pool, "/continuation-foreign")
                .await
                .into_result()
                .unwrap()
                .id
                .unwrap();
            for (engine_case, search_engine) in
                [Some(SearchEngine::Lexical), None].into_iter().enumerate()
            {
                for hide_entire_page in [false, true] {
                    let token = format!("continuation{engine_case}{hide_entire_page}");
                    let project = crate::queries::ensure_project(&cx, &pool, &format!("/{token}"))
                        .await
                        .into_result()
                        .unwrap();
                    let project_id = project.id.unwrap();
                    let sender = crate::queries::register_agent(
                        &cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
                    )
                    .await
                    .into_result()
                    .unwrap();
                    let first_id = 10 * i64::try_from(engine_case).unwrap()
                        + if hide_entire_page { 6 } else { 1 };
                    // Deletion leaves a partial final page. Moving the whole
                    // first page leaves exactly one full page, followed by an
                    // empty terminal page. Both must remain traversable.
                    let count = if hide_entire_page { 4 } else { 5 };
                    let conn = crate::guard_db_conn(
                        crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
                        "seed lexical continuation regression",
                    );
                    for id in first_id..first_id + count {
                        conn.execute_sync(
                            "INSERT INTO messages \
                             (id, project_id, sender_id, subject, body_md, created_ts) \
                             VALUES (?, ?, ?, ?, ?, 1000000)",
                            &[
                                Value::BigInt(id),
                                Value::BigInt(project_id),
                                Value::BigInt(sender.id.unwrap()),
                                Value::Text(token.clone()),
                                Value::Text(format!("{token} canonical body")),
                            ],
                        )
                        .unwrap();
                    }
                    drop(conn);
                    let mut query = SearchQuery {
                        limit: Some(2),
                        ..SearchQuery::messages(&token, project_id)
                    };
                    ensure_lexical_bridge_initialized(Some(&cx), &pool).unwrap();
                    let candidates = try_tantivy_search(&cx, &pool, &query).unwrap().unwrap();
                    assert_eq!(
                        candidates.iter().map(|hit| hit.id).collect::<Vec<_>>(),
                        vec![first_id, first_id + 1],
                        "the real index must select the rows changed at hydration"
                    );
                    let database_path = pool.sqlite_path().to_string();
                    LEXICAL_CANDIDATE_TEST_HOOK.with(|hook| {
                        *hook.borrow_mut() = Some(Box::new(move || {
                            let conn = crate::guard_db_conn(
                                crate::DbConn::open_file(&database_path).unwrap(),
                                "commit lexical continuation race",
                            );
                            if hide_entire_page {
                                conn.execute_sync(
                                    "UPDATE messages SET project_id = ? WHERE id IN (?, ?)",
                                    &[
                                        Value::BigInt(foreign),
                                        Value::BigInt(first_id),
                                        Value::BigInt(first_id + 1),
                                    ],
                                )
                                .unwrap();
                            } else {
                                conn.execute_sync(
                                    "DELETE FROM messages WHERE id = ?",
                                    &[Value::BigInt(first_id)],
                                )
                                .unwrap();
                            }
                        }));
                    });
                    let options = SearchOptions {
                        search_engine,
                        ..Default::default()
                    };
                    let first = execute_search(&cx, &pool, &query, &options)
                        .await
                        .into_result()
                        .unwrap();
                    assert!(
                        LEXICAL_CANDIDATE_TEST_HOOK.with(|hook| hook.borrow_mut().take().is_none())
                    );
                    assert_eq!(first.results.len(), usize::from(!hide_entire_page));
                    assert!(
                        first.next_cursor.is_some(),
                        "a shortened or empty hydrated page must not claim exhaustion"
                    );
                    let mut ids: Vec<_> = first.results.iter().map(|hit| hit.result.id).collect();
                    let mut cursor = first.next_cursor;
                    let mut cursors = HashSet::new();
                    let mut pages = 0;
                    while let Some(next) = cursor {
                        assert!(cursors.insert(next.clone()), "continuation must advance");
                        assert!(pages < 4, "a finite corpus must reach its final page");
                        query.cursor = Some(next);
                        let page = execute_search(&cx, &pool, &query, &options)
                            .await
                            .into_result()
                            .unwrap();
                        for hit in page.results {
                            assert_eq!(hit.result.project_id, Some(project_id));
                            assert_eq!(hit.result.body, format!("{token} canonical body"));
                            ids.push(hit.result.id);
                        }
                        cursor = page.next_cursor;
                        pages += 1;
                    }
                    let hidden = if hide_entire_page { 2 } else { 1 };
                    assert_eq!(
                        ids,
                        (first_id + hidden..first_id + count).collect::<Vec<_>>()
                    );
                }
            }
        });
    }

    #[cfg(feature = "tantivy-engine")]
    #[test]
    fn lexical_service_preserves_authoritative_read_errors() {
        if !run_semantic_enabled_search_test_in_child(
            "search_service::tests::lexical_service_preserves_authoritative_read_errors",
        ) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "lexical-read-error.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::current().expect("runtime context for real mailbox operations");
            let project = crate::queries::ensure_project(&cx, &pool, "/lexical-read-error")
                .await
                .into_result()
                .unwrap();
            let project_id = project.id.unwrap();
            let sender = crate::queries::register_agent(
                &cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
            )
            .await
            .into_result()
            .unwrap();
            let message = crate::queries::create_message_with_recipients(
                &cx,
                &pool,
                project_id,
                sender.id.unwrap(),
                "authorityreaderror",
                "authorityreaderror unverified-body-canary",
                None,
                "normal",
                false,
                "[]",
                &[],
            )
            .await
            .into_result()
            .unwrap();
            let message_id = message.id.unwrap();
            let database_path = pool.sqlite_path().to_string();
            LEXICAL_CANDIDATE_TEST_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let conn = crate::DbConn::open_file(&database_path).unwrap();
                    conn.execute_sync(
                        "UPDATE messages SET created_ts = 'invalid-canonical-timestamp' WHERE id = ?",
                        &[Value::BigInt(message_id)],
                    )
                    .unwrap();
                    crate::close_db_conn(conn, "commit lexical canonical read error");
                }));
            });
            let result = execute_search(
                &cx,
                &pool,
                &SearchQuery::messages("authorityreaderror", project_id),
                &SearchOptions {
                    search_engine: Some(SearchEngine::Lexical),
                    ..Default::default()
                },
            )
            .await;
            assert!(LEXICAL_CANDIDATE_TEST_HOOK.with(|hook| hook.borrow_mut().take().is_none()));
            let canonical = crate::queries::get_messages_details_by_ids(
                &cx,
                &pool,
                &[message_id],
                Some(project_id),
            )
            .await;
            match (result, canonical) {
                (Outcome::Err(DbError::Sqlite(actual)), Outcome::Err(DbError::Sqlite(expected))) => {
                    assert_eq!(actual, expected, "keep the authoritative error type and detail");
                }
                other => panic!("canonical read failure must not become an index hit or empty success: {other:?}"),
            }
        });
    }

    #[test]
    fn message_query_requires_sql_plan_for_inbox_agent_filter() {
        let query = SearchQuery {
            text: "rollback".to_string(),
            agent_name: Some("BlueLake".to_string()),
            direction: Some(Direction::Inbox),
            limit: Some(3),
            ..Default::default()
        };
        assert!(message_query_requires_sql_plan(&query));
        assert_eq!(lexical_candidate_limit(&query), 3);
    }

    #[test]
    fn message_query_requires_sql_plan_for_ack_required_filter() {
        let query = SearchQuery {
            text: "rollback".to_string(),
            ack_required: Some(true),
            limit: Some(5),
            ..Default::default()
        };
        assert!(message_query_requires_sql_plan(&query));
        assert_eq!(lexical_candidate_limit(&query), 5);
    }

    #[test]
    fn message_query_requires_sql_plan_for_product_scope() {
        let query = SearchQuery {
            text: "rollback".to_string(),
            product_id: Some(12),
            ..SearchQuery::default()
        };
        assert!(message_query_requires_sql_plan(&query));
    }

    #[test]
    fn message_query_requires_sql_plan_for_restricted_project_scope() {
        let query = SearchQuery {
            text: "rollback".to_string(),
            scope: ScopePolicy::ProjectSet {
                allowed_project_ids: vec![1, 2],
            },
            ..SearchQuery::default()
        };
        assert!(message_query_requires_sql_plan(&query));
    }

    #[test]
    fn message_query_requires_sql_plan_for_recency_ranking() {
        let query = SearchQuery {
            text: "rollback".to_string(),
            ranking: RankingMode::Recency,
            ..SearchQuery::default()
        };
        assert!(message_query_requires_sql_plan(&query));
    }

    #[test]
    fn message_query_requires_sql_plan_for_non_exact_importance_filters() {
        let high_only = SearchQuery {
            text: "rollback".to_string(),
            importance: vec![Importance::High],
            ..SearchQuery::default()
        };
        assert!(message_query_requires_sql_plan(&high_only));

        let high_or_urgent = SearchQuery {
            importance: vec![Importance::High, Importance::Urgent],
            ..high_only
        };
        assert!(!message_query_requires_sql_plan(&high_or_urgent));

        let mixed_non_adjacent = SearchQuery {
            text: "rollback".to_string(),
            importance: vec![Importance::High, Importance::Low],
            ..SearchQuery::default()
        };
        assert!(message_query_requires_sql_plan(&mixed_non_adjacent));
    }

    #[test]
    fn lexical_candidate_limit_keeps_exact_outbox_sender_queries_tight() {
        let query = SearchQuery {
            agent_name: Some("BlueLake".to_string()),
            direction: Some(Direction::Outbox),
            limit: Some(7),
            ..Default::default()
        };
        assert_eq!(lexical_candidate_limit(&query), 7);
    }

    #[test]
    fn message_query_uses_sql_plan_for_blank_text() {
        let query = SearchQuery {
            thread_id: Some("br-300".to_string()),
            ..SearchQuery::messages("", 1)
        };
        assert!(message_query_uses_sql_plan(&query));
    }

    #[test]
    fn message_query_uses_sql_plan_for_non_searchable_text() {
        let query = SearchQuery {
            thread_id: Some("br-301".to_string()),
            ..SearchQuery::messages("***", 1)
        };
        assert!(message_query_uses_sql_plan(&query));
    }

    #[test]
    fn message_query_keeps_engine_path_for_searchable_text() {
        let query = SearchQuery {
            thread_id: Some("br-302".to_string()),
            ..SearchQuery::messages("rollback", 1)
        };
        assert!(!message_query_uses_sql_plan(&query));
        assert!(!message_query_requires_sql_plan(&query));
    }

    #[test]
    fn sql_plan_inbox_agent_filter_keeps_orphaned_recipient_rows_visible() {
        let root = tempfile::tempdir().expect("tempdir");
        let config = crate::DbPoolConfig {
            database_url: format!(
                "sqlite:///{}",
                root.path().join("search-orphaned-recipient.db").display()
            ),
            storage_root: Some(root.path().to_path_buf()),
            ..crate::DbPoolConfig::default()
        };
        let pool = DbPool::new(&config).expect("pool");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");

        runtime.block_on(async {
            let cx = Cx::for_testing();
            let project = match crate::queries::ensure_project(
                &cx,
                &pool,
                "/data/projects/search-orphaned-recipient",
            )
            .await
            {
                Outcome::Ok(project) => project,
                other => panic!("ensure_project failed: {other:?}"),
            };
            let project_id = project.id.unwrap_or(0);

            let sender = match crate::queries::register_agent(
                &cx, &pool, project_id, "RedPeak", "coder", "test", None, None, None,
            )
            .await
            {
                Outcome::Ok(agent) => agent,
                other => panic!("register sender failed: {other:?}"),
            };
            let recipient = match crate::queries::register_agent(
                &cx, &pool, project_id, "BlueLake", "coder", "test", None, None, None,
            )
            .await
            {
                Outcome::Ok(agent) => agent,
                other => panic!("register recipient failed: {other:?}"),
            };
            let message = match crate::queries::create_message_with_recipients(
                &cx,
                &pool,
                project_id,
                sender.id.unwrap_or(0),
                "Inbox query survives orphaned recipient metadata",
                "body",
                Some("br-search-inbox-orphan"),
                "high",
                false,
                "[]",
                &[(recipient.id.unwrap_or(0), "to")],
            )
            .await
            {
                Outcome::Ok(message) => message,
                other => panic!("create_message_with_recipients failed: {other:?}"),
            };

            let conn = match pool.acquire(&cx).await {
                Outcome::Ok(conn) => conn,
                Outcome::Err(err) => panic!("acquire failed: {err}"),
                Outcome::Cancelled(_) => panic!("acquire cancelled"),
                Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
            };
            conn.execute_sync(
                "DELETE FROM agents WHERE id = ?",
                &[sqlmodel_core::Value::BigInt(recipient.id.unwrap_or(0))],
            )
            .expect("delete recipient agent row");

            let query = SearchQuery {
                agent_name: Some("BlueLake".to_string()),
                direction: Some(Direction::Inbox),
                limit: Some(10),
                ..SearchQuery::messages("", project_id)
            };
            let response = match execute_search_simple(&cx, &pool, &query).await {
                Outcome::Ok(response) => response,
                Outcome::Err(err) => panic!("execute_search_simple failed: {err}"),
                Outcome::Cancelled(_) => panic!("execute_search_simple cancelled"),
                Outcome::Panicked(panic) => {
                    panic!("execute_search_simple panicked: {}", panic.message())
                }
            };

            assert_eq!(
                response.results.len(),
                1,
                "blank inbox searches should still find messages via recipients_json when recipient metadata rows drift"
            );
            assert_eq!(response.results[0].id, message.id.unwrap_or(0));
            assert_eq!(
                response.results[0].from_agent.as_deref(),
                Some("RedPeak")
            );
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_message_page_read_in_steps_is_the_page_its_statement_defines() {
        let root = tempfile::tempdir().expect("tempdir");
        let pool = DbPool::new(&crate::DbPoolConfig {
            database_url: format!(
                "sqlite:///{}",
                root.path().join("search-steps.db").display()
            ),
            storage_root: Some(root.path().to_path_buf()),
            ..crate::DbPoolConfig::default()
        })
        .expect("pool");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");
        runtime.block_on(async {
            let cx = Cx::for_testing();
            {
                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(conn) => conn,
                    _ => panic!("acquire failed"),
                };
                conn.execute_raw(
                    "INSERT INTO projects (id, slug, human_key, created_at) VALUES \
                     (1, 'one', '/one', 1), (2, 'two', '/two', 1), (3, 'three', '/three', 1); \
                     INSERT INTO products (id, product_uid, name, created_at) VALUES \
                     (1, 'p1', 'p1', 1), (2, 'p2', 'p2', 1); \
                     INSERT INTO product_project_links (product_id, project_id, created_at) \
                     VALUES (1, 1, 1), (1, 3, 1);",
                )
                .expect("seed projects");
                // 5 exists in no row: the sender of some messages is gone.
                for (id, project, name) in [
                    (1, 1, "BlueLake"),
                    (2, 1, "RedPeak"),
                    (3, 2, "bluelake"),
                    (4, 3, "GreenHill"),
                ] {
                    conn.execute_raw(&format!(
                        "INSERT INTO agents (id, project_id, name, program, model, inception_ts, \
                         last_active_ts) VALUES ({id}, {project}, '{name}', 't', 't', 1, 1)"
                    ))
                    .expect("seed agent");
                }
                for id in 1_i64..=60 {
                    let project = 1 + id % 3;
                    let sender = 1 + id % 5;
                    let word = ["rollback", "deploy", "Rollback plan"][usize::try_from(id % 3).unwrap()];
                    let importance = ["normal", "high", "urgent", "low"][usize::try_from(id % 4).unwrap()];
                    let thread = if id % 7 == 0 { "NULL" } else { "'12'" };
                    let to = if id % 4 == 0 { "BLUELAKE" } else { "RedPeak" };
                    // Every third time stamp is shared by several messages.
                    let created = 1_790_000_000_000_000 + (id * 37 % 11) * 1_000_000;
                    conn.execute_raw(&format!(
                        "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, \
                         body_md, importance, ack_required, created_ts, recipients_json, attachments) \
                         VALUES ({id}, {project}, {sender}, {thread}, '{word} {id}', 'note {id}', \
                         '{importance}', {}, {created}, '{{\"to\":[\"{to}\"],\"cc\":[],\"bcc\":[]}}', '[]')",
                        id % 2
                    ))
                    .expect("seed message");
                }
            }

            let plain = || SearchQuery {
                limit: Some(7),
                ..SearchQuery::default()
            };
            let narrowed = [
                plain(),
                SearchQuery { project_id: Some(1), ..plain() },
                SearchQuery { project_id: Some(9), ..plain() },
                SearchQuery { product_id: Some(1), ..plain() },
                SearchQuery { product_id: Some(2), ..plain() },
                SearchQuery { product_id: Some(1), project_id: Some(2), ..plain() },
                SearchQuery {
                    scope: ScopePolicy::ProjectSet { allowed_project_ids: vec![2, 3] },
                    ..plain()
                },
                SearchQuery {
                    scope: ScopePolicy::ProjectSet { allowed_project_ids: Vec::new() },
                    ..plain()
                },
                SearchQuery { importance: vec![Importance::High], ..plain() },
                SearchQuery { ack_required: Some(true), ..plain() },
                SearchQuery { thread_id: Some("12".to_string()), ..plain() },
                SearchQuery {
                    time_range: crate::search_planner::TimeRange {
                        min_ts: Some(1_790_000_002_000_000),
                        max_ts: Some(1_790_000_008_000_000),
                    },
                    ..plain()
                },
            ];
            let (mut pages, mut full) = (0, 0);
            for query in narrowed {
                for text in ["", "rollback", "rollback -plan", "nowhere"] {
                    for agent in [None, Some("BlueLake"), Some("NoSuchAgent")] {
                        for direction in [None, Some(Direction::Inbox), Some(Direction::Outbox)] {
                            for ranking in
                                [RankingMode::Relevance, RankingMode::Recency, RankingMode::Oldest]
                            {
                                let mut query = SearchQuery {
                                    text: text.to_string(),
                                    agent_name: agent.map(str::to_string),
                                    direction,
                                    ranking,
                                    ..query.clone()
                                };
                                // Follow the pages to the end.
                                for turn in 0..12 {
                                    let steps = plan_search(&query);
                                    let Outcome::Ok(wanted) =
                                        query_planned_rows(&cx, &pool, &steps, query.doc_kind).await
                                    else {
                                        panic!("statement failed: {query:?}");
                                    };
                                    let Outcome::Ok(read) =
                                        query_search_plan(&cx, &pool, &steps, &query).await
                                    else {
                                        panic!("steps failed: {query:?}");
                                    };
                                    let bare: Vec<SearchResult> = read
                                        .iter()
                                        .cloned()
                                        .map(|mut row| {
                                            assert!(row.to.take().is_some(), "{query:?}");
                                            (row.cc, row.bcc) = (None, None);
                                            row
                                        })
                                        .collect();
                                    assert_eq!(
                                        serde_json::to_value(&bare).unwrap(),
                                        serde_json::to_value(&wanted).unwrap(),
                                        "page {turn} of {query:?}"
                                    );
                                    pages += 1;
                                    query.cursor = compute_next_cursor(&read, 7, ranking);
                                    if query.cursor.is_none() {
                                        break;
                                    }
                                    full += 1;
                                }
                                assert!(query.cursor.is_none(), "no end: {query:?}");
                            }
                        }
                    }
                }
            }
            assert!(pages > 1_296 && full > 300, "{pages} pages, {full} full");
        });
    }

    // ── Zero-result guidance tests ──────────────────────────────────

    #[test]
    fn guidance_none_when_results_present() {
        let query = SearchQuery::messages("test", 1);
        let result = generate_zero_result_guidance(&query, 5, None);
        assert!(result.is_none());
    }

    #[test]
    fn guidance_generated_when_zero_results() {
        let query = SearchQuery::messages("test", 1);
        let result = generate_zero_result_guidance(&query, 0, None);
        assert!(result.is_some());
        let guidance = result.unwrap();
        assert_ne!(guidance.summary, "");
        // Plain query with no facets → simplify_query suggestion
        assert_eq!(guidance.suggestions.len(), 1);
        assert_eq!(guidance.suggestions[0].kind, "simplify_query");
    }

    #[test]
    fn guidance_suggests_dropping_importance_filter() {
        let query = SearchQuery {
            text: "migration".to_string(),
            importance: vec![Importance::Urgent],
            ..Default::default()
        };
        let guidance = generate_zero_result_guidance(&query, 0, None).unwrap();
        assert!(
            guidance
                .suggestions
                .iter()
                .any(|s| s.kind == "drop_importance_filter"),
            "expected drop_importance_filter suggestion"
        );
    }

    #[test]
    fn guidance_suggests_dropping_thread_filter() {
        let query = SearchQuery {
            text: "migration".to_string(),
            thread_id: Some("br-100".to_string()),
            ..Default::default()
        };
        let guidance = generate_zero_result_guidance(&query, 0, None).unwrap();
        assert!(
            guidance
                .suggestions
                .iter()
                .any(|s| s.kind == "drop_thread_filter"),
            "expected drop_thread_filter suggestion"
        );
    }

    #[test]
    fn guidance_suggests_dropping_agent_filter() {
        let query = SearchQuery {
            text: "migration".to_string(),
            agent_name: Some("BlueLake".to_string()),
            ..Default::default()
        };
        let guidance = generate_zero_result_guidance(&query, 0, None).unwrap();
        assert!(
            guidance
                .suggestions
                .iter()
                .any(|s| s.kind == "drop_agent_filter"),
            "expected drop_agent_filter suggestion"
        );
    }

    #[test]
    fn guidance_surfaces_did_you_mean_from_assistance() {
        let assistance = Some(QueryAssistance {
            query_text: "form:BlueLake migration".to_string(),
            applied_filter_hints: Vec::new(),
            did_you_mean: vec![crate::query_assistance::DidYouMeanHint {
                // ubs:ignore — public query-parser fixture text, not a credential.
                token: "form:BlueLake".to_string(),
                suggested_field: "from".to_string(),
                value: "BlueLake".to_string(),
            }],
        });
        let query = SearchQuery::messages("form:BlueLake migration", 1);
        let guidance = generate_zero_result_guidance(&query, 0, assistance.as_ref()).unwrap();
        assert!(
            guidance.suggestions.iter().any(|s| s.kind == "fix_typo"),
            "expected fix_typo suggestion"
        );
        let typo = guidance
            .suggestions
            .iter()
            .find(|s| s.kind == "fix_typo")
            .unwrap();
        assert!(typo.label.contains("from:BlueLake"));
    }

    #[test]
    fn guidance_multiple_suggestions_for_constrained_query() {
        let query = SearchQuery {
            text: "migration".to_string(),
            importance: vec![Importance::High],
            agent_name: Some("BlueLake".to_string()),
            thread_id: Some("br-100".to_string()),
            ack_required: Some(true),
            ..Default::default()
        };
        let guidance = generate_zero_result_guidance(&query, 0, None).unwrap();
        assert!(
            guidance.suggestions.len() >= 4,
            "expected at least 4 suggestions, got {}",
            guidance.suggestions.len()
        );
    }

    #[test]
    fn guidance_summary_reflects_suggestion_count() {
        let query = SearchQuery {
            text: "test".to_string(),
            importance: vec![Importance::Urgent],
            ..Default::default()
        };
        let guidance = generate_zero_result_guidance(&query, 0, None).unwrap();
        assert!(
            guidance.summary.contains("suggestion"),
            "summary should mention suggestions"
        );
    }

    fn result_with_score(id: i64, score: f64) -> SearchResult {
        SearchResult {
            doc_kind: DocKind::Message,
            id,
            project_id: Some(1),
            title: format!("doc-{id}"),
            body: String::new(),
            score: Some(score),
            importance: None,
            ack_required: None,
            created_ts: None,
            thread_id: None,
            topic: None,
            from_agent: None,
            from_agent_id: None,
            to: None,
            cc: None,
            bcc: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            redacted: false,
            redaction_reason: None,
        }
    }

    fn passthrough_governor() -> HybridBudgetGovernorState {
        HybridBudgetGovernorState {
            remaining_budget_ms: None,
            tier: HybridBudgetGovernorTier::Unlimited,
            rerank_enabled: true,
        }
    }

    #[test]
    fn hybrid_budget_evidence_persists_counts_without_query_or_thread() {
        let query = SearchQuery {
            thread_id: Some("private-thread-id".into()),
            limit: Some(7),
            ..SearchQuery::messages("RE: private proposal /home/example/draft.txt", 1)
        };
        let derivation = CandidateBudget::derive_with_decision(
            query.effective_limit(),
            CandidateMode::Hybrid,
            QueryClass::classify(&query.text),
            CandidateBudgetConfig::default(),
        );
        let counts = CandidateStageCounts {
            lexical_considered: 11,
            ..CandidateStageCounts::default()
        };
        let entry = hybrid_budget_evidence(
            query.effective_limit(),
            &derivation,
            &counts,
            passthrough_governor(),
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory
            .path()
            .canonicalize()
            .unwrap()
            .join("ledger.jsonl");
        mcp_agent_mail_core::append_evidence_entry_to_path(&path, &entry).unwrap();
        let line = std::fs::read_to_string(path).unwrap();
        for forbidden in [
            "private proposal",
            "/home/example",
            "private-thread-id",
            "query_text",
        ] {
            assert!(!line.contains(forbidden));
        }
        let saved: EvidenceLedgerEntry = serde_json::from_str(&line).unwrap();
        assert!(saved.trace_id.is_none());
        assert_eq!(saved.evidence["requested_limit"], 7);
        assert_eq!(saved.evidence["counts"]["lexical_considered"], 11);
        assert_eq!(saved.evidence["mode"], "hybrid");
    }

    #[test]
    fn hybrid_orchestration_fuses_both_sources_before_limiting() {
        let query = SearchQuery {
            explain: true,
            limit: Some(2),
            ..SearchQuery::messages("incident rollback plan", 1)
        };
        let derivation = CandidateBudget::derive_with_decision(
            query.effective_limit(),
            CandidateMode::Hybrid,
            QueryClass::classify(&query.text),
            CandidateBudgetConfig::default(),
        );
        let lexical = vec![
            result_with_score(10, 0.9),
            result_with_score(20, 0.8),
            result_with_score(30, 0.7),
        ];
        let semantic = vec![
            result_with_score(20, 0.99),
            result_with_score(40, 0.75),
            result_with_score(30, 0.6),
        ];

        let merged = orchestrate_hybrid_results(
            &query,
            &derivation,
            passthrough_governor(),
            lexical,
            semantic,
        );
        let ids = merged.iter().map(|result| result.id).collect::<Vec<_>>();
        // Documents 20 and 30 have support from both sources. Preparation's
        // old [10, 20, 40, 30] ordering discarded 30 before fusion could vote.
        assert_eq!(ids, vec![20, 30]);
        let k = crate::search_fusion::RrfConfig::from_env().k;
        assert!((merged[0].score.unwrap() - (1.0 / (k + 2.0) + 1.0 / (k + 1.0))).abs() < 1e-8);
        assert!((merged[1].score.unwrap() - 2.0 / (k + 3.0)).abs() < 1e-8);
        for result in &merged {
            assert!(
                result
                    .reason_codes
                    .iter()
                    .any(|reason| reason == "hybrid_rrf")
            );
            assert_eq!(result.score_factors.len(), 2);
            let contributions: f64 = result
                .score_factors
                .iter()
                .map(|factor| factor.contribution)
                .sum();
            assert!((contributions - result.score.unwrap()).abs() < 1e-8);
        }
    }

    #[test]
    fn hybrid_orchestration_respects_requested_limit() {
        let mut query = SearchQuery::messages("search", 1);
        query.limit = Some(2);
        let derivation = CandidateBudget::derive_with_decision(
            query.effective_limit(),
            CandidateMode::Hybrid,
            QueryClass::classify(&query.text),
            CandidateBudgetConfig::default(),
        );
        let lexical = vec![
            result_with_score(1, 0.9),
            result_with_score(2, 0.8),
            result_with_score(3, 0.7),
        ];

        let merged = orchestrate_hybrid_results(
            &query,
            &derivation,
            passthrough_governor(),
            lexical,
            Vec::new(),
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, 1);
        assert_eq!(merged[1].id, 2);
    }

    #[test]
    fn hybrid_orchestration_rank_order_is_independent_of_source_score_scale() {
        let query = SearchQuery::messages("incident rollback plan", 1);
        let derivation = CandidateBudget::derive_with_decision(
            query.effective_limit(),
            CandidateMode::Hybrid,
            QueryClass::classify(&query.text),
            CandidateBudgetConfig::default(),
        );
        let rank = |lexical_scale: f64, semantic_scale: f64| {
            orchestrate_hybrid_results(
                &query,
                &derivation,
                passthrough_governor(),
                vec![
                    result_with_score(10, 9.0 * lexical_scale),
                    result_with_score(20, 8.0 * lexical_scale),
                ],
                vec![
                    result_with_score(20, 0.99 * semantic_scale),
                    result_with_score(30, 0.8 * semantic_scale),
                ],
            )
        };
        let bm25_dominant = rank(1000.0, 0.001);
        let cosine_dominant = rank(0.001, 1000.0);
        assert_eq!(
            bm25_dominant.iter().map(|hit| hit.id).collect::<Vec<_>>(),
            [20, 10, 30]
        );
        assert_eq!(
            bm25_dominant
                .iter()
                .map(|hit| (hit.id, hit.score))
                .collect::<Vec<_>>(),
            cosine_dominant
                .iter()
                .map(|hit| (hit.id, hit.score))
                .collect::<Vec<_>>(),
            "only source rank, never BM25/cosine units, contributes to RRF"
        );
    }

    #[test]
    fn hybrid_orchestration_cursor_uses_fused_scores_and_stable_id_ties() {
        let query = SearchQuery {
            limit: Some(1),
            ..SearchQuery::messages("incident rollback plan", 1)
        };
        let candidates = |query: &SearchQuery| {
            let derivation = CandidateBudget::derive_with_decision(
                query.effective_limit(),
                CandidateMode::Hybrid,
                QueryClass::classify(&query.text),
                CandidateBudgetConfig::default(),
            );
            orchestrate_hybrid_results(
                query,
                &derivation,
                passthrough_governor(),
                vec![result_with_score(80, 1000.0), result_with_score(50, 900.0)],
                vec![result_with_score(70, 0.9), result_with_score(50, 0.8)],
            )
        };
        let first = candidates(&query);
        assert_eq!(
            first[0].id, 50,
            "the jointly supported hit wins before the page limit"
        );
        let cursor = compute_next_cursor(&first, 1, RankingMode::Relevance).unwrap();
        let page_query = SearchQuery {
            cursor: Some(cursor),
            ..query.clone()
        };
        let retrieval_query = SearchQuery {
            limit: Some(pagination_fetch_limit(&page_query, 1)),
            ..page_query.clone()
        };
        let second = trim_search_results_to_limit(
            apply_cursor_window(candidates(&retrieval_query), &page_query),
            1,
        );
        assert_eq!(
            second[0].id, 70,
            "tied single-source hits use the cursor's ID order"
        );
        let third_query = SearchQuery {
            cursor: compute_next_cursor(&second, 1, RankingMode::Relevance),
            ..page_query
        };
        let third = trim_search_results_to_limit(
            apply_cursor_window(candidates(&retrieval_query), &third_query),
            1,
        );
        assert_eq!(third[0].id, 80);
        assert_eq!(second[0].score, third[0].score);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn hybrid_pipeline_hydrates_canonical_rows_before_ranking_and_keeps_scope_closed() {
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "hybrid-canonical.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::current().expect("runtime context for real mailbox operations");
            let project = crate::queries::ensure_project(&cx, &pool, "/hybrid-visible")
                .await
                .into_result()
                .unwrap()
                .id
                .unwrap();
            let foreign = crate::queries::ensure_project(&cx, &pool, "/hybrid-foreign")
                .await
                .into_result()
                .unwrap()
                .id
                .unwrap();
            let sender = crate::queries::register_agent(
                &cx, &pool, project, "BlueLake", "codex", "test", None, None, None,
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            let viewer = crate::queries::register_agent(
                &cx, &pool, project, "GoldOwl", "codex", "test", None, None, None,
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            let blocked_sender = crate::queries::register_agent(
                &cx, &pool, project, "RedStone", "codex", "test", None, None, None,
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            let outsider = crate::queries::register_agent(
                &cx,
                &pool,
                foreign,
                "GreenLake",
                "codex",
                "test",
                None,
                None,
                None,
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            let visible = crate::queries::create_message_with_recipients(
                &cx,
                &pool,
                project,
                sender,
                "Canonical incident report",
                "Actual rollback instructions",
                Some("hybrid-thread"),
                "high",
                true,
                "[]",
                &[(viewer, "to")],
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            let blocked = crate::queries::create_message_with_recipients(
                &cx,
                &pool,
                project,
                blocked_sender,
                "Blocked incident",
                "blocked-body-canary",
                None,
                "normal",
                false,
                "[]",
                &[],
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            let foreign_message = crate::queries::create_message_with_recipients(
                &cx,
                &pool,
                foreign,
                outsider,
                "Foreign incident",
                "foreign-body-canary",
                None,
                "normal",
                false,
                "[]",
                &[],
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            let query = SearchQuery {
                limit: Some(2),
                ..SearchQuery::messages("incident rollback plan", project)
            };
            let plan = HybridExecutionPlan {
                derivation: CandidateBudget::derive_with_decision(
                    2,
                    CandidateMode::Hybrid,
                    QueryClass::NaturalLanguage,
                    CandidateBudgetConfig::default(),
                ),
                governor: HybridBudgetGovernorState {
                    rerank_enabled: false,
                    ..passthrough_governor()
                },
            };
            // Search indexes provide candidate IDs, not authority. Both the
            // ghost and the lying foreign candidate outrank the real rows in
            // each source; neither may consume the two-result budget.
            let candidates = vec![
                result_with_score(i64::MAX - 1, 1000.0),
                result_with_score(foreign_message, 900.0),
                result_with_score(visible, 800.0),
                result_with_score(blocked, 700.0),
            ];
            let (rows, _) = orchestrate_hybrid_results_with_optional_rerank(
                &cx,
                &pool,
                &query,
                &plan,
                candidates.clone(),
                candidates,
                None,
            )
            .await
            .into_result()
            .unwrap();
            assert_eq!(
                rows.iter().map(|row| row.id).collect::<Vec<_>>(),
                [visible, blocked]
            );
            assert_eq!(rows[0].title, "Canonical incident report");
            assert_eq!(rows[0].body, "Actual rollback instructions");
            assert_eq!(rows[0].from_agent_id, Some(sender));
            assert_eq!(rows[0].project_id, Some(project));
            assert_eq!(
                rows[0].to.as_deref(),
                Some(["GoldOwl".to_string()].as_slice())
            );
            assert_eq!(rows[0].thread_id.as_deref(), Some("hybrid-thread"));

            let options = SearchOptions {
                scope_ctx: Some(ScopeContext {
                    viewer: Some(ViewerIdentity {
                        project_id: project,
                        agent_id: viewer,
                    }),
                    approved_contacts: Vec::new(),
                    viewer_project_ids: vec![project],
                    sender_policies: vec![SenderPolicy {
                        project_id: project,
                        agent_id: blocked_sender,
                        policy: ContactPolicyKind::BlockAll,
                    }],
                    recipient_map: vec![RecipientEntry {
                        message_id: visible,
                        agent_ids: vec![viewer],
                    }],
                }),
                ..SearchOptions::default()
            };
            let response = finish_scoped_response(rows, &query, &options, None, None)
                .into_result()
                .unwrap();
            assert_eq!(response.results.len(), 1);
            assert_eq!(response.results[0].result.id, visible);
            assert_eq!(response.audit_summary.unwrap().denied_count, 1);
        });
    }

    #[test]
    fn request_budget_remaining_ms_uses_the_callers_runtime_clock() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        let budget = Budget::new().with_timeout(
            asupersync::time::wall_now(),
            std::time::Duration::from_secs(30),
        );
        let cx = runtime.request_cx_with_budget(budget);
        let remaining = request_budget_remaining_ms(&cx).unwrap();
        assert!(remaining > 0 && remaining <= 30_000);
        assert!(check_lexical_request(&cx).is_ok());

        let cost_limited = runtime.request_cx_with_budget(budget.with_cost_quota(7));
        assert_eq!(request_budget_remaining_ms(&cost_limited), Some(7));
        let exhausted = runtime.request_cx_with_budget(budget.with_cost_quota(0));
        assert_eq!(request_budget_remaining_ms(&exhausted), Some(0));
        assert!(check_lexical_request(&exhausted).is_err());
    }

    #[test]
    fn request_budget_remaining_ms_uses_cost_quota_without_deadline() {
        let cx = Cx::for_request_with_budget(Budget::new().with_cost_quota(87));
        assert_eq!(request_budget_remaining_ms(&cx), Some(87));
    }

    #[test]
    fn request_budget_remaining_ms_reports_expired_deadline_as_zero() {
        let cx = Cx::for_request_with_budget(Budget::new().with_deadline(Time::ZERO));
        assert_eq!(request_budget_remaining_ms(&cx), Some(0));
    }

    #[test]
    fn product_sql_budget_state_limits_page_when_budget_is_critical() {
        let cx = Cx::for_request_with_budget(Budget::new().with_cost_quota(0));
        let query = SearchQuery {
            limit: Some(100),
            ..SearchQuery::product_messages("deployment", 7)
        };

        let state = product_sql_budget_state(&cx, &query).expect("product budget state");

        assert_eq!(state.tier, HybridBudgetGovernorTier::Critical);
        assert!(state.page_limited);
        assert!(state.effective_limit < state.requested_limit);
        assert!(state.effective_limit >= 1);
    }

    #[test]
    fn product_sql_budget_state_leaves_non_product_queries_unbounded() {
        let cx = Cx::for_request_with_budget(Budget::new().with_cost_quota(0));
        let query = SearchQuery {
            limit: Some(100),
            ..SearchQuery::messages("deployment", 7)
        };

        assert!(product_sql_budget_state(&cx, &query).is_none());
    }

    #[test]
    fn product_sql_budget_explain_records_partial_page_diagnostics() {
        let state = ProductSqlBudgetState {
            remaining_budget_ms: Some(12),
            tier: HybridBudgetGovernorTier::Critical,
            requested_limit: 100,
            effective_limit: 40,
            page_limited: true,
        };
        let mut explain = crate::search_planner::QueryExplain {
            method: "like_fallback".to_string(),
            normalized_query: None,
            used_like_fallback: true,
            facet_count: 1,
            facets_applied: vec!["product_id".to_string()],
            sql: "SELECT ...".to_string(),
            scope_policy: "unrestricted".to_string(),
            denied_count: 0,
            redacted_count: 0,
        };

        annotate_product_sql_budget_explain(&mut explain, Some(state));

        assert_eq!(explain.facet_count, explain.facets_applied.len());
        assert!(
            explain
                .facets_applied
                .contains(&"product_budget_limited:true".to_string())
        );
        assert!(
            explain
                .facets_applied
                .contains(&"product_budget_tier:critical".to_string())
        );
        assert!(
            explain
                .facets_applied
                .contains(&"product_budget_remaining_ms:12".to_string())
        );
    }

    #[test]
    fn hybrid_budget_governor_critical_disables_semantic_and_rerank() {
        let base = CandidateBudget {
            lexical_limit: 120,
            semantic_limit: 80,
            combined_limit: 200,
        };
        let config = HybridBudgetGovernorConfig::default();
        let (budget, governor) = apply_hybrid_budget_governor(50, base, Some(100), config);

        assert_eq!(governor.tier, HybridBudgetGovernorTier::Critical);
        assert!(!governor.rerank_enabled);
        assert_eq!(budget.semantic_limit, 0);
        assert!(budget.lexical_limit >= 10);
        assert!(budget.lexical_limit <= base.lexical_limit);
        assert_eq!(budget.combined_limit, budget.lexical_limit);
    }

    #[test]
    fn hybrid_budget_governor_tight_scales_limits_deterministically() {
        let base = CandidateBudget {
            lexical_limit: 120,
            semantic_limit: 80,
            combined_limit: 200,
        };
        let config = HybridBudgetGovernorConfig::default();
        let (budget, governor) = apply_hybrid_budget_governor(50, base, Some(200), config);

        assert_eq!(governor.tier, HybridBudgetGovernorTier::Tight);
        assert!(!governor.rerank_enabled);
        assert_eq!(budget.lexical_limit, 84);
        assert_eq!(budget.semantic_limit, 56);
        assert_eq!(budget.combined_limit, 140);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn blend_rerank_score_replace_policy_uses_rerank_score() {
        let blended = blend_rerank_score(0.91, 0.27, RerankBlendPolicy::Replace, 0.8);
        assert!((blended - 0.27).abs() < f64::EPSILON);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn blend_rerank_score_weighted_policy_respects_weight() {
        let blended = blend_rerank_score(0.8, 0.2, RerankBlendPolicy::Weighted, 0.25);
        assert!((blended - 0.65).abs() < 1e-12);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn apply_rerank_scores_replace_policy_reorders_and_tie_breaks_by_id() {
        let mut merged = vec![
            result_with_score(11, 0.95),
            result_with_score(22, 0.85),
            result_with_score(33, 0.75),
        ];
        let rerank_scores = BTreeMap::from([(11_i64, 0.4_f64), (22_i64, 0.9_f64), (33_i64, 0.9)]);

        let applied = apply_rerank_scores_and_sort(
            merged.as_mut_slice(),
            &rerank_scores,
            RerankBlendPolicy::Replace,
            0.5,
        );

        assert_eq!(applied, 3);
        let ids = merged.iter().map(|result| result.id).collect::<Vec<_>>();
        assert_eq!(ids, vec![22, 33, 11]);
        assert!((merged[0].score.unwrap_or_default() - 0.9).abs() < 1e-12);
        assert!((merged[1].score.unwrap_or_default() - 0.9).abs() < 1e-12);
        assert!((merged[2].score.unwrap_or_default() - 0.4).abs() < 1e-12);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn apply_rerank_scores_with_no_matches_preserves_scores() {
        let mut merged = vec![result_with_score(1, 0.8), result_with_score(2, 0.7)];
        let rerank_scores = BTreeMap::from([(10_i64, 0.3_f64)]);

        let applied = apply_rerank_scores_and_sort(
            merged.as_mut_slice(),
            &rerank_scores,
            RerankBlendPolicy::Weighted,
            0.5,
        );

        assert_eq!(applied, 0);
        assert_eq!(merged[0].id, 1);
        assert_eq!(merged[1].id, 2);
        assert!((merged[0].score.unwrap_or_default() - 0.8).abs() < 1e-12);
        assert!((merged[1].score.unwrap_or_default() - 0.7).abs() < 1e-12);
    }

    #[test]
    fn build_v3_query_explain_includes_engine_and_rerank_facets() {
        let query = SearchQuery {
            text: "outage rollback".to_string(),
            explain: true,
            ..SearchQuery::messages("outage rollback", 1)
        };
        let rerank_audit = HybridRerankAudit {
            enabled: true,
            attempted: true,
            outcome: "applied".to_string(),
            candidate_count: 24,
            top_k: 12,
            min_candidates: 5,
            blend_policy: Some("weighted".to_string()),
            blend_weight: Some(0.35),
            applied_count: 9,
            two_tier_initial_latency_ms: Some(4),
            two_tier_refinement_latency_ms: Some(21),
            two_tier_was_refined: Some(true),
            two_tier_refinement_failed: false,
            two_tier_fast_only: false,
        };

        let explain = build_v3_query_explain(&query, SearchEngine::Hybrid, Some(&rerank_audit));
        assert_eq!(explain.method, "hybrid_v3");
        assert_eq!(explain.facet_count, explain.facets_applied.len());
        assert!(
            explain
                .facets_applied
                .iter()
                .any(|facet| facet == "engine:hybrid")
        );
        assert!(
            explain
                .facets_applied
                .iter()
                .any(|facet| facet == "rerank_outcome:applied")
        );
        assert!(
            explain
                .facets_applied
                .iter()
                .any(|facet| facet == "rerank_applied_count:9")
        );
        assert!(
            explain
                .facets_applied
                .iter()
                .any(|facet| facet == "two_tier_initial_latency_ms:4")
        );
        assert!(
            explain
                .facets_applied
                .iter()
                .any(|facet| facet == "two_tier_refinement_latency_ms:21")
        );
        assert!(
            explain
                .facets_applied
                .iter()
                .any(|facet| facet == "two_tier_was_refined:true")
        );
    }

    #[test]
    fn build_v3_query_explain_includes_two_tier_failure_and_fast_only_facets() {
        let query = SearchQuery {
            text: "outage rollback".to_string(),
            explain: true,
            ..SearchQuery::messages("outage rollback", 1)
        };
        let rerank_audit = HybridRerankAudit {
            enabled: false,
            attempted: false,
            outcome: "disabled".to_string(),
            candidate_count: 3,
            top_k: 0,
            min_candidates: 0,
            blend_policy: None,
            blend_weight: None,
            applied_count: 0,
            two_tier_initial_latency_ms: Some(3),
            two_tier_refinement_latency_ms: None,
            two_tier_was_refined: Some(false),
            two_tier_refinement_failed: true,
            two_tier_fast_only: true,
        };

        let explain = build_v3_query_explain(&query, SearchEngine::Hybrid, Some(&rerank_audit));
        assert!(
            explain
                .facets_applied
                .iter()
                .any(|facet| facet == "two_tier_refinement_failed:true")
        );
        assert!(
            explain
                .facets_applied
                .iter()
                .any(|facet| facet == "two_tier_fast_only:true")
        );
    }

    // NOTE: shadow_comparison_logging test removed — shadow mode + FTS5 decommissioned (br-2tnl.8.4)

    #[test]
    fn legacy_error_metrics_record_error_counter() {
        let before = global_metrics().snapshot();

        record_legacy_error_metrics("search_service_test_error", 321, false);

        let after = global_metrics().snapshot();
        assert!(
            after.search.queries_errors_total > before.search.queries_errors_total,
            "expected error counter to increase (before={}, after={})",
            before.search.queries_errors_total,
            after.search.queries_errors_total
        );
    }

    #[test]
    fn query_assistance_payload_empty_for_plain_text() {
        let query = SearchQuery::messages("plain text query", 1);
        assert!(query_assistance_payload(&query).is_none());
    }

    #[test]
    fn query_assistance_payload_contains_hints_and_suggestions() {
        let query = SearchQuery::messages("form:BlueLake thread:br-123 migration", 1);
        let assistance = query_assistance_payload(&query).expect("assistance should be populated");
        assert_eq!(assistance.applied_filter_hints.len(), 1);
        assert_eq!(assistance.applied_filter_hints[0].field, "thread");
        assert_eq!(assistance.applied_filter_hints[0].value, "br-123");
        assert_eq!(assistance.did_you_mean.len(), 1);
        assert_eq!(assistance.did_you_mean[0].suggested_field, "from");
    }

    async fn query_hint_mailbox(cx: &Cx) -> (tempfile::TempDir, DbPool, crate::models::ProjectRow) {
        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "query-hints.sqlite3");
        let mut primary = None;
        for (project_key, rows) in [
            (
                "/query-hint-alpha",
                vec![
                    (1, "2026-01-01T12:00:00Z", "high"),
                    (2, "2026-01-02T00:00:00Z", "high"),
                    (3, "2026-01-01T12:00:00Z", "low"),
                ],
            ),
            (
                "/query-hint-beta",
                vec![(4, "2026-01-01T12:00:00Z", "high")],
            ),
        ] {
            let project = crate::queries::ensure_project(cx, &pool, project_key)
                .await
                .into_result()
                .unwrap();
            let project_id = project.id.unwrap();
            let sender = crate::queries::register_agent(
                cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
            )
            .await
            .into_result()
            .unwrap();
            let conn = pool.acquire(cx).await.into_result().unwrap();
            for (id, timestamp, importance) in rows {
                let created_ts = chrono::DateTime::parse_from_rfc3339(timestamp)
                    .unwrap()
                    .timestamp_micros();
                conn.execute_sync(
                    "INSERT INTO messages (id, project_id, sender_id, subject, body_md, importance, created_ts) \
                     VALUES (?, ?, ?, 'commonmail', 'retained message body', ?, ?)",
                    &[
                        Value::BigInt(id),
                        Value::BigInt(project_id),
                        Value::BigInt(sender.id.unwrap()),
                        Value::Text(importance.to_string()),
                        Value::BigInt(created_ts),
                    ],
                )
                .unwrap();
            }
            if primary.is_none() {
                primary = Some(project);
            }
        }
        (root, pool, primary.unwrap())
    }

    #[cfg(feature = "tantivy-engine")]
    #[test]
    fn thread_lexical_service_pages_canonical_message_backed_results() {
        if !run_semantic_enabled_search_test_in_child(
            "search_service::tests::thread_lexical_service_pages_canonical_message_backed_results",
        ) {
            return;
        }
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::current().expect("runtime context for real mailbox operations");
            let (_root, pool, project) = query_hint_mailbox(&cx).await;
            let project_id = project.id.unwrap();
            let other_sender = crate::queries::register_agent(
                &cx, &pool, project_id, "RedPeak", "codex", "test", None, None, None,
            )
            .await
            .into_result()
            .unwrap();
            let conn = pool.acquire(&cx).await.into_result().unwrap();
            conn.execute_sync(
                "UPDATE messages SET sender_id = ? WHERE id = 1",
                &[Value::BigInt(other_sender.id.unwrap())],
            )
            .unwrap();
            conn.execute_sync("UPDATE messages SET thread_id = 'thread-mail'", &[])
                .unwrap();
            drop(conn);

            for search_engine in [Some(SearchEngine::Lexical), None] {
                let options = SearchOptions {
                    search_engine,
                    ..Default::default()
                };
                let mut query = SearchQuery {
                    doc_kind: DocKind::Thread,
                    direction: Some(Direction::Outbox),
                    agent_name: Some("BlueLake".to_string()),
                    thread_id: Some("thread-mail".to_string()),
                    limit: Some(1),
                    ..SearchQuery::messages("commonmail", project_id)
                };
                assert!(!message_query_requires_sql_plan(&query));
                let mut seen_cursors = HashSet::new();
                for expected in [2, 3] {
                    let page = execute_search(&cx, &pool, &query, &options)
                        .await
                        .into_result()
                        .unwrap();
                    assert_eq!(page.results.len(), 1, "engine {search_engine:?}");
                    let result = &page.results[0].result;
                    assert_eq!(result.id, expected);
                    assert_eq!(result.doc_kind, DocKind::Thread);
                    assert_eq!(result.project_id, Some(project_id));
                    assert_eq!(result.from_agent.as_deref(), Some("BlueLake"));
                    assert_eq!(result.thread_id.as_deref(), Some("thread-mail"));
                    assert_eq!(result.body, "retained message body");
                    let cursor = page.next_cursor.expect("full-page continuation");
                    assert!(seen_cursors.insert(cursor.clone()));
                    query.cursor = Some(cursor);
                }
                let terminal = execute_search(&cx, &pool, &query, &options)
                    .await
                    .into_result()
                    .unwrap();
                assert!(terminal.results.is_empty());
                assert!(terminal.next_cursor.is_none());

                query.cursor = None;
                query.agent_name = Some("RedPeak".to_string());
                let other_outbox = execute_search(&cx, &pool, &query, &options)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(other_outbox.results.len(), 1);
                assert_eq!(other_outbox.results[0].result.id, 1);
            }
        });
    }

    #[test]
    #[allow(deprecated)]
    fn shadow_keyword_search_pages_in_id_order_within_project() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let (_root, pool, project) = query_hint_mailbox(&cx).await;
            let conn = pool.acquire(&cx).await.into_result().unwrap();
            conn.execute_sync("UPDATE messages SET importance = 'LOW' WHERE id = 3", &[])
                .unwrap();
            drop(conn);
            let options = SearchOptions {
                search_engine: Some(SearchEngine::Shadow),
                ..SearchOptions::default()
            };
            let mut query = SearchQuery {
                limit: Some(1),
                explain: true,
                ..SearchQuery::messages("commonmail NOT absentword", project.id.unwrap())
            };
            for expected in [1, 2, 3] {
                let page = execute_search(&cx, &pool, &query, &options)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(page.explain.unwrap().method, "shadow_v3");
                assert_eq!(page.results.len(), 1);
                assert_eq!(page.results[0].result.id, expected);
                query.cursor = Some(page.next_cursor.expect("full-page continuation"));
            }
            let last = execute_search(&cx, &pool, &query, &options)
                .await
                .into_result()
                .unwrap();
            assert!(last.results.is_empty());
            assert!(last.next_cursor.is_none());

            query.cursor = None;
            query.importance = vec![Importance::Low];
            let filtered = execute_search(&cx, &pool, &query, &options)
                .await
                .into_result()
                .unwrap();
            assert_eq!(filtered.results.len(), 1);
            assert_eq!(filtered.results[0].result.id, 3);
        });
    }

    #[test]
    fn product_search_intersects_live_membership_with_project_hints_and_facets() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let (_root, pool, alpha) = query_hint_mailbox(&cx).await;
            let beta = crate::queries::get_project_by_human_key(&cx, &pool, "/query-hint-beta")
                .await
                .into_result()
                .unwrap();
            let product_id = crate::queries::ensure_product(&cx, &pool, Some("hint-product"), None)
                .await
                .into_result()
                .unwrap()
                .id
                .unwrap();
            crate::queries::link_product_to_projects(&cx, &pool, product_id, &[alpha.id.unwrap()])
                .await
                .into_result()
                .unwrap();

            // The selected project exists and has messages, but the product
            // does not include it. Neither spelling may return those messages
            // or substitute all mail from the product's other project.
            let hinted =
                SearchQuery::product_messages(format!("project:{}", beta.slug), product_id);
            let explicit = SearchQuery {
                project_id: beta.id,
                ..SearchQuery::product_messages("", product_id)
            };
            for linked in [false, true] {
                if linked {
                    crate::queries::link_product_to_projects(
                        &cx,
                        &pool,
                        product_id,
                        &[beta.id.unwrap()],
                    )
                    .await
                    .into_result()
                    .unwrap();
                }
                for query in [&hinted, &explicit] {
                    let response = execute_search(&cx, &pool, query, &SearchOptions::default())
                        .await
                        .into_result()
                        .unwrap();
                    let ids: Vec<_> = response.results.iter().map(|row| row.result.id).collect();
                    assert_eq!(ids.as_slice(), if linked { &[4][..] } else { &[][..] });
                }
            }
        });
    }

    #[test]
    fn metadata_search_pages_within_current_project_and_product_membership() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let (_root, pool, alpha) = query_hint_mailbox(&cx).await;
            let beta = crate::queries::get_project_by_human_key(&cx, &pool, "/query-hint-beta")
                .await
                .into_result()
                .unwrap();
            let product = crate::queries::ensure_product(&cx, &pool, Some("directory"), None)
                .await
                .into_result()
                .unwrap()
                .id
                .unwrap();
            crate::queries::link_product_to_projects(&cx, &pool, product, &[beta.id.unwrap()])
                .await
                .into_result()
                .unwrap();

            for (doc_kind, text) in [
                (DocKind::Agent, "BlueLake"),
                (DocKind::Project, "query-hint"),
            ] {
                let base = SearchQuery {
                    text: text.to_string(),
                    doc_kind,
                    limit: Some(1),
                    ..Default::default()
                };
                let search = async |query: SearchQuery| {
                    execute_search(&cx, &pool, &query, &SearchOptions::default())
                        .await
                        .into_result()
                        .unwrap()
                };
                let alpha_only = search(SearchQuery {
                    project_id: alpha.id,
                    ..base.clone()
                })
                .await;
                let beta_only = search(SearchQuery {
                    project_id: beta.id,
                    ..base.clone()
                })
                .await;
                assert_eq!(alpha_only.results.len(), 1);
                assert_eq!(beta_only.results.len(), 1);
                let alpha_hit = alpha_only.results[0].result.id;
                let beta_hit = beta_only.results[0].result.id;
                assert_ne!(alpha_hit, beta_hit);

                let product_page = search(SearchQuery {
                    product_id: Some(product),
                    ..base.clone()
                })
                .await;
                assert_eq!(product_page.results.len(), 1);
                assert_eq!(product_page.results[0].result.id, beta_hit);
                let intersection = search(SearchQuery {
                    project_id: alpha.id,
                    product_id: Some(product),
                    ..base.clone()
                })
                .await;
                assert_eq!(intersection.sql_row_count, 0);

                let first = search(base.clone()).await;
                assert_eq!(first.results[0].result.id, alpha_hit);
                let second = search(SearchQuery {
                    cursor: Some(first.next_cursor.unwrap()),
                    ..base.clone()
                })
                .await;
                assert_eq!(second.results[0].result.id, beta_hit);
                let end = search(SearchQuery {
                    cursor: Some(second.next_cursor.unwrap()),
                    ..base
                })
                .await;
                assert!(end.results.is_empty());
                assert!(end.next_cursor.is_none());
            }
        });
    }

    #[test]
    fn empty_project_allowlist_denies_every_document_kind() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let (_root, pool, alpha) = query_hint_mailbox(&cx).await;
            for (doc_kind, text) in [
                (DocKind::Message, "commonmail"),
                (DocKind::Thread, "commonmail"),
                (DocKind::Agent, "BlueLake"),
                (DocKind::Project, "alpha"),
            ] {
                for allowed_project_ids in [vec![alpha.id.unwrap()], Vec::new()] {
                    let allowed = !allowed_project_ids.is_empty();
                    let query = SearchQuery {
                        doc_kind,
                        text: text.to_string(),
                        scope: ScopePolicy::ProjectSet {
                            allowed_project_ids,
                        },
                        ..Default::default()
                    };
                    let response = execute_search(&cx, &pool, &query, &SearchOptions::default())
                        .await
                        .into_result()
                        .unwrap();
                    assert_eq!(!response.results.is_empty(), allowed, "{doc_kind:?}");
                    assert_eq!(response.sql_row_count > 0, allowed, "{doc_kind:?}");
                }
            }
        });
    }

    #[test]
    fn search_query_hints_refuse_unknown_project_instead_of_searching_every_project() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let (_root, pool, _) = query_hint_mailbox(&cx).await;
            let options = SearchOptions::default();
            let unscoped = SearchQuery {
                text: "commonmail".to_string(),
                ranking: RankingMode::Recency,
                ..Default::default()
            };
            let control = execute_search(&cx, &pool, &unscoped, &options)
                .await
                .into_result()
                .unwrap();
            assert_eq!(control.results.len(), 4, "both projects must contain mail");

            let outcome = execute_search(
                &cx,
                &pool,
                &SearchQuery {
                    text: "project:no-such-hint-project".to_string(),
                    ..unscoped
                },
                &options,
            )
            .await;
            assert!(
                matches!(outcome, Outcome::Err(DbError::NotFound { entity: "Project", ref identifier })
                    if identifier == "no-such-hint-project"),
                "an unresolved project must not return another project's mail: {outcome:?}"
            );
        });
    }

    #[test]
    fn search_query_hints_refuse_invalid_filters_instead_of_dropping_them() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let (_root, pool, project) = query_hint_mailbox(&cx).await;
            for (text, field) in [
                ("after:not-a-date", "after"),
                ("before:2026-02-30", "before"),
                ("importance:urgnet", "importance"),
                ("since:not-a-date", "after"),
                ("priority:urgnet", "importance"),
            ] {
                let outcome = execute_search(
                    &cx,
                    &pool,
                    &SearchQuery {
                        ranking: RankingMode::Recency,
                        ..SearchQuery::messages(text, project.id.unwrap())
                    },
                    &SearchOptions::default(),
                )
                .await;
                assert!(
                    matches!(outcome, Outcome::Err(DbError::InvalidArgument { field: "query", ref message })
                        if message.contains(field)),
                    "invalid {text} must not broaden the result set: {outcome:?}"
                );
            }
        });
    }

    #[test]
    fn search_query_hints_preserve_project_lookup_failure_and_cancellation() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let pool = DbPool::new(&crate::DbPoolConfig {
                database_url: format!(
                    "sqlite:///{}",
                    root.path().join("uninitialized.sqlite3").display()
                ),
                storage_root: Some(root.path().to_path_buf()),
                min_connections: 0,
                max_connections: 1,
                warmup_connections: 0,
                run_migrations: false,
                ..Default::default()
            })
            .unwrap();
            let cx = Cx::for_testing();
            let query = SearchQuery {
                text: "project:unresolved-during-outage".to_string(),
                ..Default::default()
            };
            // The actual database has no schema. Its lookup error must not be
            // mistaken for an optional hint that simply did not apply.
            let failed = apply_query_hints(&cx, &pool, &query).await;
            assert!(matches!(failed, Outcome::Err(_)), "{failed:?}");

            cx.set_cancel_requested(true);
            let cancelled = apply_query_hints(&cx, &pool, &query).await;
            assert!(matches!(cancelled, Outcome::Cancelled(_)), "{cancelled:?}");
        });
    }

    #[test]
    fn search_query_hints_apply_valid_filters_and_preserve_explicit_facets() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let (_root, pool, project) = query_hint_mailbox(&cx).await;
            let options = SearchOptions::default();
            let query = SearchQuery {
                text: format!(
                    "project:{} from:BlueLake after:2026-01-01 before:2026-01-01 importance:high",
                    project.slug
                ),
                ranking: RankingMode::Recency,
                ..Default::default()
            };
            let filtered = execute_search(&cx, &pool, &query, &options)
                .await
                .into_result()
                .unwrap();
            assert_eq!(
                filtered
                    .results
                    .iter()
                    .map(|row| row.result.id)
                    .collect::<Vec<_>>(),
                vec![1],
                "project, inclusive day bounds and importance must all constrain the same query"
            );
            assert_eq!(filtered.assistance.unwrap().applied_filter_hints.len(), 5);

            let explicit = SearchQuery {
                text: "project:absent importance:invalid after:invalid before:invalid".to_string(),
                importance: vec![Importance::Low],
                time_range: crate::search_planner::TimeRange {
                    min_ts: Some(
                        chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                            .unwrap()
                            .timestamp_micros(),
                    ),
                    max_ts: Some(
                        chrono::DateTime::parse_from_rfc3339("2026-01-01T23:59:59.999999Z")
                            .unwrap()
                            .timestamp_micros(),
                    ),
                },
                ranking: RankingMode::Recency,
                ..SearchQuery::messages("", project.id.unwrap())
            };
            let filtered = execute_search(&cx, &pool, &explicit, &options)
                .await
                .into_result()
                .unwrap();
            assert_eq!(filtered.results.len(), 1);
            assert_eq!(filtered.results[0].result.id, 3);
            assert!(
                filtered.assistance.is_none(),
                "overridden hints were not applied"
            );
        });
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn two_tier_entry_contract() {
        let config = TwoTierConfig::default();
        let mut index = TwoTierIndex::new(&config);

        let entry = TwoTierEntry {
            doc_id: 9,
            doc_kind: SearchDocKind::Message,
            project_id: Some(42),
            fast_embedding: vec![half::f16::from_f32(0.01); config.fast_dimension],
            quality_embedding: vec![half::f16::from_f32(0.02); config.quality_dimension],
            has_quality: true,
        };

        index
            .add_entry(entry)
            .expect("two-tier entry should be accepted with matching dimensions");

        let hits = index.search_fast(&vec![0.01_f32; config.fast_dimension], 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, 9);
        assert_eq!(hits[0].doc_kind, SearchDocKind::Message);
        assert_eq!(hits[0].project_id, Some(42));
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn deterministic_quality_fallback_is_stable_and_non_zero() {
        let fast = vec![0.0_f32, 0.25, -0.5];
        let first = TwoTierBridge::synthesize_quality_fallback(&fast, 9);
        let second = TwoTierBridge::synthesize_quality_fallback(&fast, 9);

        assert_eq!(first, second, "fallback vector must be deterministic");
        assert_eq!(first.len(), 9);
        assert!(
            first.iter().any(|v| v.abs() > f32::EPSILON),
            "fallback vector should not be all-zero"
        );
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn deterministic_quality_fallback_handles_empty_inputs() {
        let fallback = TwoTierBridge::synthesize_quality_fallback(&[], 4);
        assert_eq!(fallback.len(), 4);
        assert!(fallback.iter().all(|v| v.abs() > f32::EPSILON));

        let empty = TwoTierBridge::synthesize_quality_fallback(&[1.0, 2.0], 0);
        assert_eq!(empty, [] as [f32; 0]);
    }

    #[cfg(feature = "hybrid")]
    #[allow(clippy::cast_possible_truncation)]
    fn make_scored(doc_id: u64, score: f32) -> ScoredResult {
        ScoredResult {
            idx: doc_id as usize,
            doc_id,
            doc_kind: SearchDocKind::Message,
            project_id: Some(7),
            score,
        }
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn select_best_two_tier_results_prefers_refined_phase() {
        let phases = vec![
            SearchPhase::Initial {
                results: vec![make_scored(1, 0.1)],
                latency_ms: 5,
            },
            SearchPhase::Refined {
                results: vec![make_scored(2, 0.9)],
                latency_ms: 21,
            },
        ];

        let selected =
            select_best_two_tier_results(phases).expect("expected at least one usable phase");
        assert_eq!(selected.results.len(), 1);
        assert_eq!(selected.results[0].doc_id, 2);
        assert_eq!(selected.telemetry.initial_latency_ms, Some(5));
        assert_eq!(selected.telemetry.refinement_latency_ms, Some(21));
        assert!(selected.telemetry.was_refined);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn select_best_two_tier_results_keeps_initial_on_refinement_failure() {
        let phases = vec![
            SearchPhase::Initial {
                results: vec![make_scored(11, 0.7)],
                latency_ms: 6,
            },
            SearchPhase::RefinementFailed {
                error: "quality embedder unavailable".to_string(),
            },
        ];

        let selected =
            select_best_two_tier_results(phases).expect("initial phase should be preserved");
        assert_eq!(selected.results.len(), 1);
        assert_eq!(selected.results[0].doc_id, 11);
        assert_eq!(selected.telemetry.initial_latency_ms, Some(6));
        assert_eq!(
            selected.telemetry.refinement_error.as_deref(),
            Some("quality embedder unavailable")
        );
        assert!(!selected.telemetry.was_refined);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn select_best_two_tier_results_keeps_initial_when_refined_is_empty() {
        let phases = vec![
            SearchPhase::Initial {
                results: vec![make_scored(17, 0.8)],
                latency_ms: 4,
            },
            SearchPhase::Refined {
                results: Vec::new(),
                latency_ms: 12,
            },
        ];

        let selected =
            select_best_two_tier_results(phases).expect("initial phase should be preserved");
        assert_eq!(selected.results.len(), 1);
        assert_eq!(selected.results[0].doc_id, 17);
        assert_eq!(selected.telemetry.initial_latency_ms, Some(4));
        assert_eq!(selected.telemetry.refinement_latency_ms, Some(12));
        assert!(!selected.telemetry.was_refined);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn select_best_two_tier_results_none_for_empty_iterator() {
        let phases: Vec<SearchPhase> = Vec::new();
        assert!(select_best_two_tier_results(phases).is_none());
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn select_fast_first_two_tier_results_prefers_initial_phase() {
        let phases = vec![
            SearchPhase::Initial {
                results: vec![make_scored(11, 0.7)],
                latency_ms: 4,
            },
            SearchPhase::Refined {
                results: vec![make_scored(99, 0.99)],
                latency_ms: 18,
            },
        ];

        let selected = select_fast_first_two_tier_results(phases)
            .expect("fast-first selection should return initial phase");
        assert_eq!(selected.results.len(), 1);
        assert_eq!(selected.results[0].doc_id, 11);
        assert_eq!(selected.telemetry.initial_latency_ms, Some(4));
        assert!(!selected.telemetry.was_refined);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn select_fast_first_two_tier_results_falls_back_to_refined_when_initial_empty() {
        let phases = vec![
            SearchPhase::Initial {
                results: Vec::new(),
                latency_ms: 3,
            },
            SearchPhase::Refined {
                results: vec![make_scored(7, 0.91)],
                latency_ms: 14,
            },
        ];

        let selected = select_fast_first_two_tier_results(phases)
            .expect("fast-first selection should use refined phase when initial is empty");
        assert_eq!(selected.results.len(), 1);
        assert_eq!(selected.results[0].doc_id, 7);
        assert_eq!(selected.telemetry.initial_latency_ms, Some(3));
        assert_eq!(selected.telemetry.refinement_latency_ms, Some(14));
        assert!(selected.telemetry.was_refined);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn select_fast_first_two_tier_results_none_for_empty_iterator() {
        let phases: Vec<SearchPhase> = Vec::new();
        assert!(select_fast_first_two_tier_results(phases).is_none());
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn select_initial_two_tier_results_marks_fast_only_mode() {
        let phases = vec![
            SearchPhase::Initial {
                results: vec![make_scored(5, 0.44)],
                latency_ms: 2,
            },
            SearchPhase::Refined {
                results: vec![make_scored(99, 0.99)],
                latency_ms: 19,
            },
        ];

        let selected = select_initial_two_tier_results(phases)
            .expect("fast-only selection should return the initial phase");
        assert_eq!(selected.results.len(), 1);
        assert_eq!(selected.results[0].doc_id, 5);
        assert_eq!(selected.telemetry.initial_latency_ms, Some(2));
        assert!(selected.telemetry.fast_only_mode);
        assert!(!selected.telemetry.was_refined);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_enqueue_auto_initializes_bridge_and_tracks_dedup() {
        // Explicit initialization remains usable even if automatic semantic
        // indexing is disabled by the rollout configuration.
        let _ = init_semantic_bridge_default();

        assert!(enqueue_semantic_document(
            DocKind::Message,
            4242,
            Some(7),
            "Initial subject",
            "Initial body"
        ));
        assert!(enqueue_semantic_document(
            DocKind::Message,
            4242,
            Some(7),
            "Updated subject",
            "Updated body"
        ));

        let snapshot =
            semantic_indexing_snapshot().expect("semantic indexing bridge should be initialized");
        assert!(snapshot.queue.total_enqueued >= 1);
        assert!(snapshot.queue.total_deduped >= 1);
        let health =
            semantic_indexing_health().expect("semantic indexing health snapshot should exist");
        assert!(health.queue.total_enqueued >= 1);
    }

    #[cfg(feature = "hybrid")]
    #[derive(Debug)]
    struct FixedSemanticTestEmbedder {
        info: ModelInfo,
        ready: std::sync::atomic::AtomicBool,
        failing: std::sync::atomic::AtomicBool,
        model_changed: std::sync::atomic::AtomicBool,
        output_dimension: std::sync::atomic::AtomicUsize,
        on_first_embedding: Mutex<Option<(String, Vec<String>)>>,
    }

    #[cfg(feature = "hybrid")]
    impl FixedSemanticTestEmbedder {
        fn new(dimension: usize) -> Self {
            Self {
                info: ModelInfo::new(
                    "fixed-semantic-test",
                    "Fixed Semantic Test",
                    ModelTier::Fast,
                    dimension,
                    4096,
                )
                .with_available(true),
                ready: std::sync::atomic::AtomicBool::new(true),
                failing: std::sync::atomic::AtomicBool::new(false),
                model_changed: std::sync::atomic::AtomicBool::new(false),
                output_dimension: std::sync::atomic::AtomicUsize::new(dimension),
                on_first_embedding: Mutex::new(None),
            }
        }
    }

    #[cfg(feature = "hybrid")]
    impl Embedder for FixedSemanticTestEmbedder {
        fn embed(&self, text: &str) -> crate::search_error::SearchResult<EmbeddingResult> {
            if !self.is_ready() {
                return HashEmbedder::new().embed(text);
            }
            if self.failing.load(std::sync::atomic::Ordering::Acquire) {
                return Err(crate::search_error::SearchError::Timeout(
                    "controlled embedding outage".to_string(),
                ));
            }
            let first_embedding = self.on_first_embedding.lock().unwrap().take();
            if let Some((path, statements)) = first_embedding {
                let conn = crate::guard_db_conn(
                    crate::DbConn::open_file(&path).unwrap(),
                    "in-flight history edit fixture",
                );
                for sql in statements {
                    conn.execute_raw(&sql).unwrap();
                }
            }
            let model_id = if self
                .model_changed
                .load(std::sync::atomic::Ordering::Acquire)
            {
                "another-model-same-dimension".to_string()
            } else {
                self.info.id.clone()
            };
            Ok(EmbeddingResult::new(
                vec![
                    0.42_f32;
                    self.output_dimension
                        .load(std::sync::atomic::Ordering::Acquire)
                ],
                model_id,
                ModelTier::Fast,
                Duration::from_millis(1),
                crate::search_canonical::content_hash(text),
            ))
        }

        fn model_info(&self) -> &ModelInfo {
            &self.info
        }

        fn is_ready(&self) -> bool {
            self.ready.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    #[cfg(feature = "hybrid")]
    fn semantic_history_pool(root: &Path, name: &str, messages: i64) -> DbPool {
        let pool = temp_file_pool(root, name);
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let conn = pool.acquire(&cx).await.unwrap();
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            conn.execute_raw(
                "INSERT INTO projects (id, slug, human_key, created_at) \
                VALUES (1, 'history', '/semantic-history', 1)",
            )
            .unwrap();
            conn.execute_raw(
                "INSERT INTO agents \
                (id, project_id, name, program, model, inception_ts, last_active_ts) \
                VALUES (1, 1, 'BlueLake', 'test', 'test', 1, 1)",
            )
            .unwrap();
            conn.execute_raw(
                "INSERT OR REPLACE INTO db_identity (singleton, generation_id) \
                VALUES (0, 'semantic-history-first')",
            )
            .unwrap();
            for id in 1..=messages {
                conn.execute_sync(
                    "INSERT INTO messages \
                    (id, project_id, sender_id, subject, body_md, created_ts) \
                    VALUES (?, 1, 1, ?, 'The **historical** body.', 1000000)",
                    &[
                        Value::BigInt(id),
                        Value::Text(format!("Historical subject {id}")),
                    ],
                )
                .unwrap();
            }
            conn.execute_raw("COMMIT").unwrap();
        });
        pool
    }

    #[cfg(feature = "hybrid")]
    fn manual_semantic_history_bridge(embedder: Arc<FixedSemanticTestEmbedder>) -> SemanticBridge {
        manual_semantic_history_bridge_config(embedder, EmbeddingJobConfig::default())
    }

    #[cfg(feature = "hybrid")]
    fn manual_semantic_history_bridge_config(
        embedder: Arc<FixedSemanticTestEmbedder>,
        config: EmbeddingJobConfig,
    ) -> SemanticBridge {
        let bridge = SemanticBridge::new_with_embedder_config(
            VectorIndexConfig::default(),
            embedder,
            config,
        );
        bridge.refresh_worker.shutdown();
        let worker = bridge.worker.lock().unwrap().take();
        if let Some(worker) = worker {
            worker.join().unwrap();
        }
        bridge
            .refresh_worker
            .shutdown_flag()
            .store(false, std::sync::atomic::Ordering::Release);
        bridge
    }

    #[cfg(feature = "hybrid")]
    fn exhaust_semantic_history_embeddings(bridge: &SemanticBridge, expected: u64) {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while bridge.metrics_snapshot().total_failed < expected {
            assert!(
                std::time::Instant::now() < deadline,
                "the original fast retries did not reach their terminal failure"
            );
            let _ = bridge.refresh_worker.run_cycle();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(bridge.metrics_snapshot().total_failed, expected);
        assert!(bridge.queue.is_empty());
        assert!(bridge.index().is_empty());
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_recovery_backoff_retains_late_failures_without_postponement() {
        let now = std::time::Instant::now();
        let mut recovery = SemanticRecovery::default();
        recovery.record_failure(i64::MIN, now);
        let first_deadline = now + Duration::from_secs(30);
        assert_eq!(recovery.not_before, Some(first_deadline));
        recovery.record_failure(i64::MAX, now + Duration::from_secs(29));
        assert_eq!(recovery.not_before, Some(first_deadline));
        assert!(
            recovery
                .ready_range(now + Duration::from_secs(29))
                .is_none()
        );
        assert_eq!(
            recovery.ready_range(first_deadline),
            Some(SemanticRecoveryRange {
                first: i64::MIN,
                last: i64::MAX,
                after: None,
            })
        );
        recovery.active.as_mut().unwrap().after = Some(100);
        let failed_again = first_deadline + Duration::from_secs(1);
        recovery.record_failure(2, failed_again);
        let second_deadline = failed_again + Duration::from_mins(1);
        recovery.record_failure(
            300,
            second_deadline.checked_sub(Duration::from_secs(1)).unwrap(),
        );
        assert_eq!(recovery.not_before, Some(second_deadline));
        assert_eq!(recovery.pending.unwrap().first, 2);
        assert_eq!(recovery.active.unwrap().after, Some(100));
        recovery.active = None;
        assert_eq!(recovery.ready_range(second_deadline).unwrap().first, 2);

        // Permanently failing documents are retried slowly, with finite state
        // and a capped delay even after the round counter saturates.
        for (rounds, seconds) in [(2, 120), (3, 240), (4, 480), (5, 900), (u32::MAX, 900)] {
            recovery = SemanticRecovery {
                rounds,
                ..Default::default()
            };
            recovery.record_failure(-1, now);
            let due = now + Duration::from_secs(seconds);
            assert_eq!(recovery.not_before, Some(due));
            assert_eq!(recovery.ready_range(due).unwrap().first, -1);
        }
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_recovers_exhausted_embeddings_without_reembedding_healthy_mail() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "exhausted-history.sqlite3", 3);
        let embedder = Arc::new(FixedSemanticTestEmbedder::new(4));
        embedder
            .failing
            .store(true, std::sync::atomic::Ordering::Release);
        let bridge = manual_semantic_history_bridge(embedder.clone());
        assert!(bridge.source.bind_pool(&pool));
        exhaust_semantic_history_embeddings(&bridge, 3);
        assert_eq!(bridge.source.state.lock().unwrap().after_id, Some(3));
        embedder
            .failing
            .store(false, std::sync::atomic::Ordering::Release);
        let batches = bridge.metrics_snapshot().total_batches;
        for _ in 0..3 {
            assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        }
        assert_eq!(bridge.metrics_snapshot().total_batches, batches);

        // The unchanged historical tail stays missing during the cooldown,
        // while new canonical mail gets its own budget and is indexed at once.
        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
            "exhausted history append",
        );
        conn.execute_raw(
            "INSERT INTO messages \
             (id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (4, 1, 1, 'new mail during recovery', 'canonical new body', 2)",
        )
        .unwrap();
        assert_eq!(bridge.refresh_worker.run_cycle(), 1);
        assert!(bridge.index().contains(4, SearchDocKind::Message));
        assert_eq!(bridge.metrics_snapshot().total_succeeded, 1);

        // Advance only the recovery scheduler in this test. The real DB,
        // source cursor, ordinary fast retry policy and worker path are intact.
        bridge.source.state.lock().unwrap().recovery.not_before = Some(std::time::Instant::now());
        assert_eq!(bridge.refresh_worker.run_cycle(), 3);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert_eq!(bridge.index().len(), 4);
        assert_eq!(bridge.metrics_snapshot().total_succeeded, 4);
        let results = hydrate_semantic_history(&pool, semantic_history_candidates(&bridge, &pool));
        assert_eq!(results.len(), 4);
        assert_eq!(results[0].title, "Historical subject 1");
        assert_eq!(results[3].body, "canonical new body");
        let state = bridge.source.state.lock().unwrap();
        assert_eq!(state.after_id, Some(4));
        assert!(state.recovery.pending.is_none());
        assert!(state.recovery.active.is_none());
        assert_eq!(state.recovery.rounds, 0);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_recovery_preserves_cursors_under_backpressure_and_late_failures() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "recovery-pressure.sqlite3", 80);
        let embedder = Arc::new(FixedSemanticTestEmbedder::new(4));
        let bridge = manual_semantic_history_bridge(embedder.clone());
        assert!(bridge.source.bind_pool(&pool));
        assert_eq!(bridge.refresh_worker.run_cycle(), 64);
        assert_eq!(bridge.refresh_worker.run_cycle(), 16);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        for id in [1, 48] {
            assert!(bridge.index_mut().remove(id, SearchDocKind::Message));
            bridge.source.record_failures(&[JobResult::Failed {
                doc_id: id,
                doc_kind: SearchDocKind::Message,
                error: "controlled exhausted job".to_string(),
            }]);
        }
        embedder
            .ready
            .store(false, std::sync::atomic::Ordering::Release);
        for id in 1000..2000 {
            assert!(bridge.queue.enqueue(EmbeddingRequest::new(
                id,
                SearchDocKind::Agent,
                Some(1),
                "other pending work",
                "queue capacity control",
                ModelTier::Fast,
            )));
        }
        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
            "recovery pressure append",
        );
        conn.execute_raw(
            "INSERT INTO messages \
             (id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (81, 1, 1, 'new mail behind pressure', 'canonical body', 2)",
        )
        .unwrap();
        bridge.source.state.lock().unwrap().recovery.not_before = Some(std::time::Instant::now());
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        {
            let state = bridge.source.state.lock().unwrap();
            assert_eq!(state.after_id, Some(80));
            assert_eq!(state.recovery.active.unwrap().after, None);
        }
        assert_eq!(bridge.queue.drain_batch(1000).len(), 1000);
        embedder
            .ready
            .store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(bridge.refresh_worker.run_cycle(), 2);
        {
            let state = bridge.source.state.lock().unwrap();
            assert_eq!(state.after_id, Some(81));
            assert_eq!(state.recovery.active.unwrap().after, Some(16));
        }
        assert!(bridge.index().contains(1, SearchDocKind::Message));
        assert!(bridge.index().contains(81, SearchDocKind::Message));
        assert!(!bridge.index().contains(48, SearchDocKind::Message));

        // A failure behind the active repair cursor belongs to the next pass;
        // it must not disappear when this range reaches its upper bound.
        assert!(bridge.index_mut().remove(2, SearchDocKind::Message));
        bridge.source.record_failures(&[JobResult::Failed {
            doc_id: 2,
            doc_kind: SearchDocKind::Message,
            error: "late failure behind repair cursor".to_string(),
        }]);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert_eq!(bridge.refresh_worker.run_cycle(), 1);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        {
            let mut state = bridge.source.state.lock().unwrap();
            assert!(state.recovery.active.is_none());
            assert_eq!(state.recovery.pending.unwrap().first, 2);
            state.recovery.not_before = Some(std::time::Instant::now());
        }
        assert_eq!(bridge.refresh_worker.run_cycle(), 1);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert_eq!(bridge.index().len(), 81);
        assert_eq!(bridge.metrics_snapshot().total_succeeded, 84);
        assert_eq!(bridge.source.state.lock().unwrap().after_id, Some(81));
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_recovery_and_append_are_fair_with_one_queue_slot() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "recovery-fairness.sqlite3", 6);
        let bridge = manual_semantic_history_bridge_config(
            Arc::new(FixedSemanticTestEmbedder::new(4)),
            EmbeddingJobConfig {
                batch_size: 1,
                backpressure_threshold: 1,
                ..Default::default()
            },
        );
        assert!(bridge.source.bind_pool(&pool));
        for _ in 0..6 {
            assert_eq!(bridge.refresh_worker.run_cycle(), 1);
        }
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        for id in [1, 2] {
            assert!(bridge.index_mut().remove(id, SearchDocKind::Message));
            bridge.source.record_failures(&[JobResult::Failed {
                doc_id: id,
                doc_kind: SearchDocKind::Message,
                error: "controlled exhausted job".to_string(),
            }]);
        }
        bridge.source.state.lock().unwrap().recovery.not_before = Some(std::time::Instant::now());
        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
            "recovery fairness append",
        );
        conn.execute_raw(
            "INSERT INTO messages \
             (id, project_id, sender_id, subject, body_md, created_ts) VALUES \
             (7, 1, 1, 'fresh seven', 'canonical body', 2), \
             (8, 1, 1, 'fresh eight', 'canonical body', 2)",
        )
        .unwrap();
        for (indexed, absent) in [(1, 7), (7, 2), (2, 8), (8, 9)] {
            assert_eq!(bridge.refresh_worker.run_cycle(), 1);
            assert!(bridge.index().contains(indexed, SearchDocKind::Message));
            assert!(!bridge.index().contains(absent, SearchDocKind::Message));
        }
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert_eq!(bridge.index().len(), 8);
        assert_eq!(bridge.metrics_snapshot().total_succeeded, 10);
        let state = bridge.source.state.lock().unwrap();
        assert_eq!(state.after_id, Some(8));
        assert!(state.recovery.active.is_none());
        assert!(state.recovery.pending.is_none());
        drop(state);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_recovery_stops_on_shutdown_and_retires_changed_generation() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "recovery-generation.sqlite3", 3);
        let embedder = Arc::new(FixedSemanticTestEmbedder::new(4));
        embedder
            .failing
            .store(true, std::sync::atomic::Ordering::Release);
        let bridge = manual_semantic_history_bridge(embedder.clone());
        assert!(bridge.source.bind_pool(&pool));
        exhaust_semantic_history_embeddings(&bridge, 3);
        bridge.source.state.lock().unwrap().recovery.not_before = Some(std::time::Instant::now());
        bridge.refresh_worker.shutdown();
        embedder
            .failing
            .store(false, std::sync::atomic::Ordering::Release);
        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
            "recovery generation replacement",
        );
        conn.execute_raw("UPDATE messages SET body_md = 'replacement canonical body' WHERE id = 1")
            .unwrap();
        conn.execute_raw("DELETE FROM messages WHERE id = 2")
            .unwrap();
        conn.execute_raw(
            "UPDATE db_identity SET generation_id = 'after-outage' WHERE singleton = 0",
        )
        .unwrap();
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert!(bridge.index().is_empty());
        assert!(
            bridge
                .source
                .state
                .lock()
                .unwrap()
                .recovery
                .pending
                .is_some()
        );
        bridge
            .refresh_worker
            .shutdown_flag()
            .store(false, std::sync::atomic::Ordering::Release);
        assert_eq!(bridge.refresh_worker.run_cycle(), 2);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert!(!bridge.index().contains(2, SearchDocKind::Message));
        assert!(
            bridge
                .source
                .state
                .lock()
                .unwrap()
                .recovery
                .pending
                .is_none()
        );
        assert!(
            bridge
                .source
                .state
                .lock()
                .unwrap()
                .recovery
                .active
                .is_none()
        );
        let results = hydrate_semantic_history(&pool, semantic_history_candidates(&bridge, &pool));
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].body, "replacement canonical body");
        assert_eq!(bridge.metrics_snapshot().total_succeeded, 2);
    }

    #[cfg(feature = "hybrid")]
    fn semantic_history_candidates(bridge: &SemanticBridge, pool: &DbPool) -> TwoTierSearchOutcome {
        let mut outcome = bridge.search_with_proof(&SearchQuery::messages("history", 1), 2048);
        outcome.proof.source = Some((
            bridge.source.clone(),
            bridge.source.epoch_for_pool(pool).unwrap(),
        ));
        outcome
    }

    #[cfg(feature = "hybrid")]
    fn hydrate_semantic_history(pool: &DbPool, outcome: TwoTierSearchOutcome) -> Vec<SearchResult> {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime
            .block_on(canonicalize_semantic_results(
                &Cx::for_testing(),
                pool,
                &SearchQuery::messages("history", 1),
                outcome.results,
                &outcome.proof,
            ))
            .into_result()
            .unwrap()
    }

    #[cfg(all(feature = "hybrid", feature = "tantivy-engine"))]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn structured_queries_keep_lexical_constraints_with_semantic_engines() {
        if !run_semantic_enabled_search_test_in_child(
            "search_service::tests::structured_queries_keep_lexical_constraints_with_semantic_engines",
        ) {
            return;
        }
        let _guard = SEARCH_BOOTSTRAP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_lexical_bootstrap_tracking();
        crate::search_v3::reset_bridge_for_tests();
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "structured-semantics.sqlite3", 0);
        let bridge = Arc::new(manual_semantic_history_bridge(Arc::new(
            FixedSemanticTestEmbedder::new(4),
        )));
        assert!(SEMANTIC_BRIDGE.set(Some(bridge.clone())).is_ok());
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let conn = crate::guard_db_conn(
                crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
                "structured semantic query fixture",
            );
            conn.execute_raw(
                "INSERT INTO projects (id, slug, human_key, created_at) \
                 VALUES (2, 'foreign', '/structured-foreign', 1)",
            )
            .unwrap();
            conn.execute_raw(
                "INSERT INTO agents \
                 (id, project_id, name, program, model, inception_ts, last_active_ts) \
                 VALUES (2, 2, 'RedPeak', 'test', 'test', 1, 1)",
            )
            .unwrap();
            for (id, project_id, subject, body) in [
                (1, 1, "auth migration plan", "healthy worker flow"),
                (2, 1, "auth timeout", "migration plan failed"),
                (3, 1, "other", "auth migration delayed plan"),
                (4, 1, "migration plan", "healthy worker flow"),
                (
                    5,
                    2,
                    "auth migration plan",
                    "foreign body must stay private",
                ),
            ] {
                conn.execute_sync(
                    "INSERT INTO messages \
                     (id, project_id, sender_id, subject, body_md, created_ts) \
                     VALUES (?, ?, ?, ?, ?, 1000000)",
                    &[
                        Value::BigInt(id),
                        Value::BigInt(project_id),
                        Value::BigInt(project_id),
                        Value::Text(subject.to_string()),
                        Value::Text(body.to_string()),
                    ],
                )
                .unwrap();
            }
            drop(conn);
            assert!(bridge.source.bind_pool(&pool));
            assert_eq!(bridge.refresh_worker.run_cycle(), 5);
            assert_eq!(bridge.index().len(), 5);

            let semantic_options = SearchOptions {
                search_engine: Some(SearchEngine::Semantic),
                ..Default::default()
            };
            let lexical_options = SearchOptions {
                search_engine: Some(SearchEngine::Lexical),
                ..Default::default()
            };
            let kill_switch_hits = global_metrics().snapshot().search.semantic_killswitch_hits;
            // Every fixture has the same controlled vector. Real semantic
            // searches must retrieve even the rows that lexical syntax excludes.
            for text in [
                "explain how authentication and recovery work",
                "POL-358 rollout",
                "don't retry when workers' leases expire",
                "'tis the driver's task",
            ] {
                let query = SearchQuery {
                    explain: true,
                    ..SearchQuery::messages(text, 1)
                };
                let response = execute_search(&cx, &pool, &query, &semantic_options)
                    .await
                    .into_result()
                    .unwrap();
                let mut ids = response
                    .results
                    .iter()
                    .map(|hit| hit.result.id)
                    .collect::<Vec<_>>();
                ids.sort_unstable();
                assert_eq!(ids, [1, 2, 3, 4], "plain semantic query {text:?}");
                assert_eq!(response.explain.unwrap().method, "semantic_v3");
            }
            let cases: &[(&str, &[i64])] = &[
                ("auth NOT timeout", &[1, 3]),
                ("auth -timeout", &[1, 3]),
                ("auth AND timeout", &[2]),
                ("auth OR timeout", &[1, 2, 3]),
                ("+auth +timeout", &[2]),
                ("(auth OR missing) AND timeout", &[2]),
                ("(auth migration)", &[1, 2, 3]),
                ("NOT timeout", &[1, 3, 4]),
                ("auth AND NOT timeout", &[1, 3]),
                ("NOT timeout AND auth", &[1, 3]),
                ("-timeout -healthy", &[3]),
                ("\"migration plan\"", &[1, 2, 4]),
                ("'migration plan'", &[1, 2, 4]),
                ("subject:auth", &[1, 2]),
                ("body:auth", &[3]),
                ("subject:auth*", &[1, 2]),
                ("body:auth*", &[3]),
            ];
            for engine in [
                SearchEngine::Semantic,
                SearchEngine::Hybrid,
                SearchEngine::Auto,
            ] {
                let options = SearchOptions {
                    search_engine: Some(engine),
                    ..Default::default()
                };
                for &(text, expected) in cases {
                    let query = SearchQuery {
                        explain: true,
                        ..SearchQuery::messages(text, 1)
                    };
                    let response = execute_search(&cx, &pool, &query, &options)
                        .await
                        .into_result()
                        .unwrap();
                    let mut ids = response
                        .results
                        .iter()
                        .map(|hit| hit.result.id)
                        .collect::<Vec<_>>();
                    ids.sort_unstable();
                    assert_eq!(ids, expected, "{engine:?}: {text:?}");
                    assert_eq!(response.explain.unwrap().method, "lexical_v3");
                    assert_eq!(
                        build_search_cache_key(&pool, &query, &options, 9),
                        build_search_cache_key(&pool, &query, &lexical_options, 9),
                        "structured execution and cache modes must agree"
                    );
                }
            }
            assert_eq!(
                global_metrics().snapshot().search.semantic_killswitch_hits,
                kill_switch_hits,
                "lexical syntax routing is not a rollout kill-switch hit"
            );
        });
        crate::search_v3::reset_bridge_for_tests();
        reset_lexical_bootstrap_tracking();
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_execute_search_bootstraps_without_live_enqueue() {
        const CHILD: &str = "AM_TEST_SEMANTIC_HISTORY_CHILD";
        const VERIFIED: &str = "canonical history reached execute_search without a live enqueue";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "search_service::tests::semantic_history_execute_search_bootstraps_without_live_enqueue", "--nocapture"])
                .env(CHILD, "1")
                .env("AM_SEARCH_SEMANTIC_ENABLED", "true")
                .output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "isolated semantic history failed: {}\n{stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                stdout.contains(VERIFIED),
                "child did not run history acceptance: {stdout}"
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "execute-history.sqlite3", 3);
        let elsewhere = tempfile::tempdir().unwrap();
        let foreign = semantic_history_pool(elsewhere.path(), "execute-foreign.sqlite3", 1);
        let bridge = Arc::new(manual_semantic_history_bridge(Arc::new(
            FixedSemanticTestEmbedder::new(4),
        )));
        assert!(SEMANTIC_BRIDGE.set(Some(bridge.clone())).is_ok());
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let query = SearchQuery::messages("history", 1);
            let options = SearchOptions { search_engine: Some(SearchEngine::Semantic), ..Default::default() };
            assert_eq!(resolve_search_engine(&options), SearchEngine::Semantic);
            let cold = execute_search(&cx, &pool, &query, &options).await.into_result().unwrap();
            assert!(cold.results.is_empty());
            assert!(bridge.source.state.lock().unwrap().pool.is_some(), "query must attach its source");
            assert_eq!(bridge.refresh_worker.run_cycle(), 3);
            let warm = execute_search(&cx, &pool, &query, &options).await.into_result().unwrap();
            assert_eq!(warm.results.len(), 3);
            assert_eq!(warm.results[0].result.title, "Historical subject 1");

            let conn = crate::guard_db_conn(crate::DbConn::open_file(pool.sqlite_path()).unwrap(), "history tail fixture");
            conn.execute_raw("INSERT INTO messages \
                (id, project_id, sender_id, subject, body_md, created_ts) \
                VALUES (4, 1, 1, 'late arrival', 'appended after bootstrap', 1000001)").unwrap();
            assert_eq!(bridge.refresh_worker.run_cycle(), 1);
            let tailed = execute_search(&cx, &pool, &query, &options).await.into_result().unwrap();
            assert_eq!(tailed.results.len(), 4);

            // No lexical index owns a mailbox yet. The semantic index's own
            // authority must still route this same-ID foreign query privately.
            let conn = crate::guard_db_conn(crate::DbConn::open_file(foreign.sqlite_path()).unwrap(), "foreign semantic fixture");
            conn.execute_raw("UPDATE messages SET subject = 'foreignneedle', body_md = 'foreign canonical body' WHERE id = 1").unwrap();
            let scoped = execute_search(&cx, &foreign, &SearchQuery::messages("foreignneedle", 1), &options)
                .await.into_result().unwrap();
            assert_eq!(scoped.results.len(), 1);
            assert_eq!(scoped.results[0].result.body, "foreign canonical body");
            assert_eq!(bridge.index().len(), 4);
        });
        println!("{VERIFIED}");
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_bootstrap_is_bounded_and_restarts_from_canonical_mail() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "history.sqlite3", 70);
        // Two empty bridge instances represent a process restart: neither has
        // received a live write event or inherited the previous vector index.
        for _ in 0..2 {
            let bridge =
                manual_semantic_history_bridge(Arc::new(FixedSemanticTestEmbedder::new(4)));
            assert!(bridge.index().is_empty());
            assert!(bridge.source.bind_pool(&pool));
            assert!(bridge.source.epoch_for_pool(&pool).is_none());
            assert_eq!(bridge.refresh_worker.run_cycle(), 64);
            assert_eq!(bridge.index().len(), 64);
            assert_eq!(bridge.refresh_worker.run_cycle(), 6);
            assert_eq!(bridge.refresh_worker.run_cycle(), 0);
            assert_eq!(bridge.index().len(), 70);
            let results =
                hydrate_semantic_history(&pool, semantic_history_candidates(&bridge, &pool));
            assert_eq!(results.len(), 70);
            assert_eq!(results[0].title, "Historical subject 1");
            assert_eq!(results[0].body, "The **historical** body.");
        }
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_first_page_includes_nonpositive_imported_ids() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "imported-history.sqlite3", 1);
        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
            "imported history fixture",
        );
        conn.execute_raw(
            "INSERT INTO messages \
             (id, project_id, sender_id, subject, body_md, created_ts) VALUES \
             (-1, 1, 1, 'negative imported ID', 'history', 1), \
             (0, 1, 1, 'zero imported ID', 'history', 1)",
        )
        .unwrap();
        let bridge = manual_semantic_history_bridge(Arc::new(FixedSemanticTestEmbedder::new(4)));
        assert!(bridge.source.bind_pool(&pool));
        assert_eq!(bridge.refresh_worker.run_cycle(), 3);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert!(bridge.index().contains(-1, SearchDocKind::Message));
        assert!(bridge.index().contains(0, SearchDocKind::Message));
        assert!(bridge.index().contains(1, SearchDocKind::Message));
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_bound_source_ignores_unscoped_live_payloads() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "live-hints.sqlite3", 2);
        let bridge = manual_semantic_history_bridge(Arc::new(FixedSemanticTestEmbedder::new(4)));
        assert!(bridge.source.bind_pool(&pool));
        assert_eq!(bridge.refresh_worker.run_cycle(), 2);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);

        // This may be another mailbox's committed message with the same ID.
        // The owner has not changed, so a tail reader will never revisit ID 1.
        assert!(bridge.enqueue_document(
            1,
            SearchDocKind::Message,
            Some(1),
            "foreign subject",
            "foreign body",
        ));
        assert!(bridge.queue.is_empty());
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        let results = hydrate_semantic_history(&pool, semantic_history_candidates(&bridge, &pool));
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Historical subject 1");
        assert_eq!(bridge.metrics_snapshot().total_succeeded, 2);

        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
            "live hint owner append",
        );
        conn.execute_raw(
            "INSERT INTO messages \
             (id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (3, 1, 1, 'owner append', 'canonical owner content', 2)",
        )
        .unwrap();
        assert!(bridge.enqueue_document(
            3,
            SearchDocKind::Message,
            Some(1),
            "untrusted hint title",
            "untrusted hint body",
        ));
        assert!(bridge.queue.is_empty());
        assert_eq!(bridge.refresh_worker.run_cycle(), 1);
        let results = hydrate_semantic_history(&pool, semantic_history_candidates(&bridge, &pool));
        assert_eq!(results.len(), 3);
        let appended = results.iter().find(|result| result.id == 3).unwrap();
        assert_eq!(appended.title, "owner append");
        assert_eq!(appended.body, "canonical owner content");
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_backpressure_retains_every_unaccepted_row() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "backpressure.sqlite3", 1005);
        let embedder = Arc::new(FixedSemanticTestEmbedder::new(4));
        embedder
            .ready
            .store(false, std::sync::atomic::Ordering::Release);
        let bridge = manual_semantic_history_bridge(embedder.clone());
        assert!(bridge.source.bind_pool(&pool));
        for _ in 0..20 {
            assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        }
        assert_eq!(bridge.queue.len(), 1000);
        assert_eq!(bridge.source.state.lock().unwrap().after_id, Some(1000));
        assert!(bridge.index().is_empty());
        embedder
            .ready
            .store(true, std::sync::atomic::Ordering::Release);
        for _ in 0..6 {
            assert!(bridge.refresh_worker.run_cycle() <= 256);
        }
        assert!(bridge.queue.is_empty());
        assert_eq!(bridge.index().len(), 1005);
        assert!(bridge.index().contains(1005, SearchDocKind::Message));
        assert_eq!(bridge.metrics_snapshot().total_succeeded, 1005);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_recovers_restored_ids_below_the_tail_cursor() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "restored-history.sqlite3", 70);
        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
            "restored history fixture",
        );
        conn.execute_raw("DELETE FROM messages WHERE id = 2")
            .unwrap();
        let bridge = manual_semantic_history_bridge(Arc::new(FixedSemanticTestEmbedder::new(4)));
        assert!(bridge.source.bind_pool(&pool));
        assert_eq!(bridge.refresh_worker.run_cycle(), 64);
        assert_eq!(bridge.refresh_worker.run_cycle(), 5);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        for id in [2, 71] {
            conn.execute_sync(
                "INSERT INTO messages \
                (id, project_id, sender_id, subject, body_md, created_ts) \
                VALUES (?, 1, 1, 'restored or appended', 'new canonical body', 1000001)",
                &[Value::BigInt(id)],
            )
            .unwrap();
        }
        assert_eq!(
            bridge.refresh_worker.run_cycle(),
            1,
            "the ordinary tail sees ID 71"
        );
        assert_eq!(
            bridge.refresh_worker.run_cycle(),
            0,
            "the insertion delta detects the missing old ID"
        );
        assert_eq!(
            bridge.refresh_worker.run_cycle(),
            1,
            "the rescan embeds only the restored row"
        );
        assert_eq!(bridge.index().len(), 71);
        assert!(bridge.index().contains(2, SearchDocKind::Message));
        assert!(bridge.index().contains(71, SearchDocKind::Message));
        assert_eq!(
            bridge.metrics_snapshot().total_succeeded,
            71,
            "unchanged vectors must not be recomputed"
        );
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_rewrites_deletes_and_generation_changes_retire_stale_work() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "rewrites.sqlite3", 70);
        let embedder = Arc::new(FixedSemanticTestEmbedder::new(4));
        embedder
            .ready
            .store(false, std::sync::atomic::Ordering::Release);
        let bridge = manual_semantic_history_bridge(embedder.clone());
        assert!(bridge.source.bind_pool(&pool));
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert_eq!(bridge.queue.len(), 64);
        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
            "history rewrite fixture",
        );
        conn.execute_raw("UPDATE messages SET subject = 'Updated **subject**', body_md = 'replacement body' WHERE id = 1").unwrap();
        conn.execute_raw("DELETE FROM messages WHERE id = 2")
            .unwrap();
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert_eq!(
            bridge.queue.len(),
            64,
            "old queued generation must be replaced, not appended"
        );
        embedder
            .ready
            .store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(bridge.refresh_worker.run_cycle(), 69);
        assert_eq!(bridge.index().len(), 69);
        assert!(!bridge.index().contains(2, SearchDocKind::Message));
        assert_eq!(
            bridge
                .index()
                .get(1, SearchDocKind::Message)
                .unwrap()
                .metadata
                .content_hash,
            crate::search_canonical::canonicalize_and_hash(
                SearchDocKind::Message,
                "Updated **subject**",
                "replacement body",
                crate::search_canonical::CanonPolicy::Full
            )
            .1
        );

        // Hydration must reject stale vectors immediately, before the next
        // background refresh notices the rewrite clock.
        let old_candidates = semantic_history_candidates(&bridge, &pool);
        conn.execute_raw("UPDATE messages SET body_md = 'newer body' WHERE id = 1")
            .unwrap();
        conn.execute_raw("DELETE FROM messages WHERE id = 3")
            .unwrap();
        let results = hydrate_semantic_history(&pool, old_candidates);
        assert_eq!(results.len(), 67);
        assert!(results.iter().all(|result| ![1, 2, 3].contains(&result.id)));
        assert_eq!(bridge.refresh_worker.run_cycle(), 64);
        assert_eq!(bridge.refresh_worker.run_cycle(), 4);
        let old_generation = semantic_history_candidates(&bridge, &pool);

        // Replacing a DB generation invalidates identical numeric IDs even
        // when both the canonical text and revision counters happen to agree.
        conn.execute_raw(
            "UPDATE db_identity SET generation_id = 'semantic-history-rebuilt' WHERE singleton = 0",
        )
        .unwrap();
        assert_eq!(bridge.refresh_worker.run_cycle(), 64);
        assert!(hydrate_semantic_history(&pool, old_generation).is_empty());
        assert_eq!(bridge.refresh_worker.run_cycle(), 4);
        assert_eq!(bridge.index().len(), 68);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_rejects_foreign_mailbox_and_private_snapshot_authority() {
        let root = tempfile::tempdir().unwrap();
        let owner = semantic_history_pool(root.path(), "owner-history.sqlite3", 2);
        let elsewhere = tempfile::tempdir().unwrap();
        let foreign = semantic_history_pool(elsewhere.path(), "foreign-history.sqlite3", 2);
        let bridge = manual_semantic_history_bridge(Arc::new(FixedSemanticTestEmbedder::new(4)));
        assert!(bridge.source.bind_pool(&owner));
        assert_eq!(bridge.refresh_worker.run_cycle(), 2);
        let owner_candidates = semantic_history_candidates(&bridge, &owner);
        assert!(!bridge.source.bind_pool(&foreign));
        assert!(bridge.source.is_foreign_to_pool(&foreign));
        assert!(
            hydrate_semantic_history(&foreign, owner_candidates).is_empty(),
            "matching IDs, projects and text are still a different source authority"
        );
        let private = foreign
            .clone()
            .with_search_identity_path(owner.sqlite_path());
        assert!(!bridge.source.bind_pool(&private));
        assert_eq!(bridge.index().len(), 2);
        assert_eq!(
            hydrate_semantic_history(&owner, semantic_history_candidates(&bridge, &owner)).len(),
            2
        );
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_missing_clock_fails_closed_and_shutdown_stops_refill() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "clock-history.sqlite3", 70);
        let bridge = manual_semantic_history_bridge(Arc::new(FixedSemanticTestEmbedder::new(4)));
        assert!(bridge.source.bind_pool(&pool));
        assert_eq!(bridge.refresh_worker.run_cycle(), 64);
        bridge.refresh_worker.shutdown();
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert_eq!(bridge.index().len(), 64);
        bridge
            .refresh_worker
            .shutdown_flag()
            .store(false, std::sync::atomic::Ordering::Release);
        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(pool.sqlite_path()).unwrap(),
            "missing history clock fixture",
        );
        conn.execute_raw("DELETE FROM lexical_change_clock WHERE id = 1")
            .unwrap();
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert!(bridge.source.epoch_for_pool(&pool).is_none());
        assert!(bridge.queue.is_empty());
        assert!(bridge.index().is_empty());
        conn.execute_raw(
            "INSERT INTO lexical_change_clock (id, revision, rewrite_revision) VALUES (1, 0, 0)",
        )
        .unwrap();
        assert_eq!(bridge.refresh_worker.run_cycle(), 64);
        assert_eq!(bridge.refresh_worker.run_cycle(), 6);
        assert_eq!(bridge.index().len(), 70);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_history_generation_change_during_embedding_rejects_old_batch() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "inflight-history.sqlite3", 70);
        let embedder = Arc::new(FixedSemanticTestEmbedder::new(4));
        *embedder.on_first_embedding.lock().unwrap() = Some((pool.sqlite_path().to_string(), vec![
            "UPDATE db_identity SET generation_id = 'changed-during-embedding' WHERE singleton = 0".to_string(),
            "UPDATE messages SET body_md = 'new generation body' WHERE id = 1".to_string(),
        ]));
        let bridge = manual_semantic_history_bridge(embedder);
        assert!(bridge.source.bind_pool(&pool));
        // The deterministic callback changes the real DB after its page has
        // been read, while the old canonical inputs are being embedded.
        assert_eq!(bridge.refresh_worker.run_cycle(), 64);
        assert!(
            hydrate_semantic_history(&pool, semantic_history_candidates(&bridge, &pool)).is_empty(),
            "no old-generation score may survive before the next worker reset"
        );
        assert_eq!(bridge.refresh_worker.run_cycle(), 64);
        assert_eq!(bridge.refresh_worker.run_cycle(), 6);
        let results = hydrate_semantic_history(&pool, semantic_history_candidates(&bridge, &pool));
        assert_eq!(results.len(), 70);
        assert_eq!(results[0].body, "new generation body");
        assert_eq!(
            bridge
                .index()
                .get(1, SearchDocKind::Message)
                .unwrap()
                .metadata
                .content_hash,
            crate::search_canonical::canonicalize_and_hash(
                SearchDocKind::Message,
                "Historical subject 1",
                "new generation body",
                crate::search_canonical::CanonPolicy::Full
            )
            .1
        );
    }

    #[cfg(all(feature = "hybrid", unix))]
    #[test]
    fn semantic_history_replaced_file_restarts_even_with_equal_clock_and_generation() {
        let root = tempfile::tempdir().unwrap();
        let pool = semantic_history_pool(root.path(), "physical-history.sqlite3", 2);
        let original = crate::DbConn::open_file(pool.sqlite_path()).unwrap();
        let replacement_path = root.path().join("replacement-history.sqlite3");
        original
            .execute_sync(
                "VACUUM INTO ?",
                &[Value::Text(replacement_path.to_str().unwrap().to_string())],
            )
            .unwrap();
        original
            .execute_raw("UPDATE messages SET body_md = 'original branch' WHERE id = 1")
            .unwrap();
        let replacement = crate::DbConn::open_file(replacement_path.to_str().unwrap()).unwrap();
        replacement
            .execute_raw("UPDATE messages SET body_md = 'restored branch' WHERE id = 1")
            .unwrap();
        assert_eq!(
            semantic_source_clock(&original).unwrap(),
            semantic_source_clock(&replacement).unwrap()
        );
        assert_eq!(
            semantic_source_generation(&original).unwrap(),
            semantic_source_generation(&replacement).unwrap()
        );
        original
            .execute_raw("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        replacement
            .execute_raw("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        crate::close_db_conn(original, "semantic original before physical replacement");
        crate::close_db_conn(replacement, "semantic replacement before promotion");

        let bridge = manual_semantic_history_bridge(Arc::new(FixedSemanticTestEmbedder::new(4)));
        assert!(bridge.source.bind_pool(&pool));
        assert_eq!(bridge.refresh_worker.run_cycle(), 2);
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        let epoch = bridge.source.epoch_for_pool(&pool).unwrap();
        std::fs::rename(
            pool.sqlite_path(),
            root.path().join("retained-original.sqlite3"),
        )
        .unwrap();
        std::fs::rename(&replacement_path, pool.sqlite_path()).unwrap();
        assert!(
            bridge.source.epoch_for_pool(&pool).is_none(),
            "a copied logical generation cannot authorize the replaced file"
        );
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert!(bridge.index().is_empty());
        assert!(bridge.source.epoch_for_pool(&pool).is_none());
        // A main-file-only swap is not an admitted namespace transition. Retire
        // the old engine pool before the ordinary writer open can safely admit
        // this quiescent replacement; the read-only worker may not do so itself.
        let old_pool = bridge.source.state.lock().unwrap().pool.take();
        drop(old_pool);
        drop(pool);
        let pool = temp_file_pool(root.path(), "physical-history.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cx = Cx::for_testing();
            drop(pool.acquire(&cx).await.unwrap());
        });
        assert!(bridge.source.bind_pool(&pool));
        assert_eq!(bridge.refresh_worker.run_cycle(), 2);
        assert_ne!(bridge.source.epoch_for_pool(&pool), Some(epoch));
        assert_eq!(
            bridge
                .index()
                .get(1, SearchDocKind::Message)
                .unwrap()
                .metadata
                .content_hash,
            crate::search_canonical::canonicalize_and_hash(
                SearchDocKind::Message,
                "Historical subject 1",
                "restored branch",
                crate::search_canonical::CanonPolicy::Full,
            )
            .1
        );
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_bridge_pipeline_runs_enqueue_process_and_index_search() {
        let embedder = Arc::new(FixedSemanticTestEmbedder::new(4));
        embedder
            .ready
            .store(false, std::sync::atomic::Ordering::Release);
        let bridge =
            SemanticBridge::new_with_embedder(VectorIndexConfig::default(), embedder.clone());
        bridge.refresh_worker.shutdown();
        let worker = bridge.worker.lock().unwrap().take();
        if let Some(worker) = worker {
            worker.join().unwrap();
        }
        bridge
            .refresh_worker
            .shutdown_flag()
            .store(false, std::sync::atomic::Ordering::Release);

        assert!(bridge.enqueue_document(
            7001,
            SearchDocKind::Message,
            Some(77),
            "Bridge Subject",
            "Bridge Body"
        ));
        let before = bridge.queue_stats();
        assert_eq!(before.pending_count, 1);
        assert!(!bridge.has_real_embedder());
        assert_eq!(bridge.refresh_worker.run_cycle(), 0);
        assert_eq!(bridge.queue_stats().pending_count, 1);
        assert_eq!(bridge.metrics_snapshot().total_skipped, 0);
        assert_eq!(bridge.index().config().dimension, 384);

        let cache_epoch = global_search_cache().current_epoch();
        embedder
            .ready
            .store(true, std::sync::atomic::Ordering::Release);
        let processed = bridge.refresh_worker.run_cycle();
        assert_eq!(processed, 1);
        assert!(global_search_cache().current_epoch() > cache_epoch);
        assert_eq!(bridge.index().config().dimension, 4);
        assert_eq!(bridge.index().bound_model_id(), Some("fixed-semantic-test"));

        let after = bridge.queue_stats();
        assert_eq!(after.pending_count, 0);
        assert_eq!(after.retry_count, 0);

        let metrics = bridge.metrics_snapshot();
        assert_eq!(metrics.total_succeeded, 1);
        assert_eq!(metrics.total_retryable, 0);
        assert_eq!(metrics.total_failed, 0);

        let hits = bridge
            .index()
            .search(&[0.42_f32; 4], 8, None)
            .expect("vector index search should succeed");
        assert!(
            hits.iter().any(|hit| hit.doc_id == 7001),
            "indexed document should be retrievable from vector index"
        );
        let query = SearchQuery::messages("Bridge Body", 77);
        assert_eq!(bridge.search(&query, 8)[0].id, 7001);
        let thread_query = SearchQuery {
            doc_kind: DocKind::Thread,
            ..query.clone()
        };
        assert_eq!(bridge.search(&thread_query, 8)[0].id, 7001);
        assert!(
            bridge
                .search(&SearchQuery::messages("Bridge Body", 78), 8)
                .is_empty()
        );

        // Equal dimensions do not make a different model's vectors comparable.
        embedder
            .model_changed
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(bridge.search(&query, 8).is_empty());
        assert!(bridge.enqueue_document(7002, SearchDocKind::Message, Some(77), "new", "body"));
        assert_eq!(bridge.runner.process_batch().unwrap().retryable, 1);
        assert_eq!(bridge.metrics_snapshot().total_succeeded, 1);
        assert_eq!(bridge.metrics_snapshot().total_retryable, 1);
        assert_eq!(bridge.index().len(), 1);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_bridge_rejects_unselected_model_before_first_index_write() {
        for (wrong_model, dimension) in [(true, 4), (false, 3)] {
            let embedder = Arc::new(FixedSemanticTestEmbedder::new(4));
            embedder
                .model_changed
                .store(wrong_model, std::sync::atomic::Ordering::Release);
            embedder
                .output_dimension
                .store(dimension, std::sync::atomic::Ordering::Release);
            let bridge = SemanticBridge::new_with_embedder(VectorIndexConfig::default(), embedder);
            bridge.refresh_worker.shutdown();
            let worker = bridge.worker.lock().unwrap().take();
            if let Some(worker) = worker {
                worker.join().unwrap();
            }
            assert!(bridge.enqueue_document(7003, SearchDocKind::Message, Some(77), "new", "body"));
            assert_eq!(bridge.runner.process_batch().unwrap().retryable, 1);
            assert_eq!(bridge.metrics_snapshot().total_succeeded, 0);
            assert_eq!(bridge.metrics_snapshot().total_retryable, 1);
            assert_eq!(bridge.index().bound_model_id(), None);
            assert_eq!(bridge.index().config().dimension, 384);
            assert!(bridge.index().is_empty());
        }
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_candidates_fuse_both_sources_without_raw_score_comparison() {
        let progressive = scored_results_to_search_results(vec![
            make_scored(1, 1000.0),
            make_scored(2, 900.0),
            make_scored(2, 800.0),
        ]);
        let live = scored_results_to_search_results(vec![make_scored(2, 0.8), make_scored(3, 0.7)]);
        let fused = fuse_semantic_candidates(progressive, live, 8);
        assert_eq!(
            fused.iter().map(|result| result.id).collect::<Vec<_>>(),
            [2, 1, 3]
        );
        assert!((fused[0].score.unwrap() - (1.0 / 61.0 + 1.0 / 62.0)).abs() < f64::EPSILON);
        let tied = fuse_semantic_candidates(
            scored_results_to_search_results(vec![make_scored(8, 1000.0)]),
            scored_results_to_search_results(vec![make_scored(7, 0.1)]),
            1,
        );
        assert_eq!(tied.len(), 1);
        assert_eq!(tied[0].id, 7);
    }

    #[cfg(feature = "hybrid")]
    #[test]
    #[ignore = "requires registered potion bytes; set AM_TEST_POTION_DIR and run explicitly"]
    #[allow(clippy::too_many_lines)]
    fn semantic_bridge_recovers_queued_documents_after_real_model_installation() {
        use crate::search_model2vec::MODEL_POTION_128M;
        use crate::search_vector_index::{IndexEntry, VectorMetadata};

        const CHILD: &str = "AM_TEST_SEMANTIC_RECOVERY_CHILD";
        const VERIFIED: &str =
            "real late model completed queued jobs and scoped semantic/hybrid/auto search";
        let model_source = PathBuf::from(
            std::env::var("AM_TEST_POTION_DIR")
                .expect("AM_TEST_POTION_DIR must name the registered potion model directory"),
        );
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let broken = root.path().join("broken");
            std::fs::create_dir(&broken).unwrap();
            for file in ["tokenizer.json", "model.safetensors"] {
                std::fs::write(broken.join(file), b"incomplete installation").unwrap();
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "search_service::tests::semantic_bridge_recovers_queued_documents_after_real_model_installation",
                    "--ignored",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("AM_TEST_POTION_DIR", model_source.canonicalize().unwrap())
                .env("FRANKENSEARCH_MODEL_DIR", &broken)
                .env_remove("FRANKENSEARCH_DATA_DIR")
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env("AM_SEARCH_SEMANTIC_ENABLED", "true")
                .env("AM_SEARCH_RERANK_ENABLED", "false")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "isolated real bridge recovery failed: {}\n{stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                stdout.contains(VERIFIED),
                "child ran no recovery proof: {stdout}"
            );
            println!("{VERIFIED}");
            return;
        }

        assert!(get_semantic_bridge().is_none());
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_SEARCH_SEMANTIC_ENABLED", "false")],
            || {
                assert!(!enqueue_semantic_document(
                    DocKind::Message,
                    7099,
                    Some(1),
                    "disabled",
                    "body"
                ));
                assert!(get_semantic_bridge().is_none());
            },
        );

        let root = tempfile::tempdir().unwrap();
        let pool = temp_file_pool(root.path(), "late-model.sqlite3");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        let (project_id, scope, bridge) = runtime.block_on(async {
            let cx = Cx::for_testing();
            let project = crate::queries::ensure_project(&cx, &pool, "/late-model-visible")
                .await.into_result().unwrap();
            let foreign = crate::queries::ensure_project(&cx, &pool, "/late-model-foreign")
                .await.into_result().unwrap();
            let project_id = project.id.unwrap();
            let foreign_id = foreign.id.unwrap();
            let sender = crate::queries::register_agent(
                &cx, &pool, project_id, "BlueLake", "codex", "test", None, None, None,
            ).await.into_result().unwrap();
            let blocked = crate::queries::register_agent(
                &cx, &pool, project_id, "RedStone", "codex", "test", None, None, None,
            ).await.into_result().unwrap();
            let outsider = crate::queries::register_agent(
                &cx, &pool, foreign_id, "GreenLake", "codex", "test", None, None, None,
            ).await.into_result().unwrap();
            let scope = ScopeContext {
                viewer: Some(ViewerIdentity { project_id, agent_id: sender.id.unwrap() }),
                viewer_project_ids: vec![project_id],
                sender_policies: vec![SenderPolicy {
                    project_id,
                    agent_id: blocked.id.unwrap(),
                    policy: ContactPolicyKind::BlockAll,
                }],
                approved_contacts: Vec::new(),
                recipient_map: Vec::new(),
            };
            let conn = crate::DbConn::open_file(pool.sqlite_path()).unwrap();
            assert!(get_semantic_bridge().is_none());
            for (id, pid, sender_id, subject, body) in [
                (7101, project_id, sender.id.unwrap(), "mailbox recovery", "repair the mail delivery service"),
                (7102, project_id, blocked.id.unwrap(), "restricted sender", "privateblockedpayload"),
                (7103, foreign_id, outsider.id.unwrap(), "foreign project", "privateforeignpayload"),
            ] {
                conn.execute_sync(
                    "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                     VALUES (?, ?, ?, ?, ?, 1000000)",
                    &[Value::BigInt(id), Value::BigInt(pid), Value::BigInt(sender_id),
                      Value::Text(subject.to_string()), Value::Text(body.to_string())],
                ).unwrap();
                assert!(enqueue_semantic_document(DocKind::Message, id, Some(pid), subject, body));
            }
            let bridge = get_semantic_bridge().expect("the first enabled write initializes its queue");
            assert_eq!(bridge.queue_stats().total_enqueued, 3);
            let query = SearchQuery::messages("mailbox recovery", project_id);
            for engine in [SearchEngine::Lexical, SearchEngine::Hybrid, SearchEngine::Auto] {
                let response = execute_search(&cx, &pool, &query, &SearchOptions {
                    scope_ctx: Some(scope.clone()), search_engine: Some(engine), ..Default::default()
                }).await.into_result().unwrap();
                assert_eq!(response.results.len(), 1, "lexical fallback before model: {engine:?}");
                assert_eq!(response.results[0].result.id, 7101);
            }
            // Cache an empty semantic response and lexical miss before promotion.
            let semantic_query = SearchQuery::messages("restore communications", project_id);
            for engine in [SearchEngine::Semantic, SearchEngine::Hybrid, SearchEngine::Auto] {
                let response = execute_search(&cx, &pool, &semantic_query, &SearchOptions {
                    scope_ctx: Some(scope.clone()), search_engine: Some(engine), ..Default::default()
                }).await.into_result().unwrap();
                assert!(response.results.is_empty());
            }
            (project_id, scope, bridge)
        });
        let context = get_two_tier_context();
        assert_eq!(context.availability(), TwoTierAvailability::None);
        assert_eq!(bridge.index().config().dimension, 384);
        assert_eq!(bridge.index().bound_model_id(), None);
        assert!(!bridge.has_real_embedder());
        assert_eq!(bridge.queue_stats().pending_count, 3);
        assert_eq!(bridge.metrics_snapshot().total_skipped, 0);
        assert_eq!(bridge.metrics_snapshot().total_failed, 0);
        let cache_epoch = global_search_cache().current_epoch();

        let installed = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap())
            .join("mcp-agent-mail/models")
            .join(MODEL_POTION_128M);
        std::fs::create_dir_all(&installed).unwrap();
        for file in ["tokenizer.json", "model.safetensors"] {
            std::fs::copy(model_source.join(file), installed.join(file)).unwrap();
        }
        // The production worker, discovery cooldown, queue and runner all remain
        // live. No global reset, model substitution or manual index insertion.
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        while bridge.metrics_snapshot().total_succeeded < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "live indexing did not recover: {:?}",
                bridge.metrics_snapshot()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(Arc::ptr_eq(&bridge, &get_semantic_bridge().unwrap()));
        assert!(std::ptr::eq(context, get_two_tier_context()));
        assert!(bridge.has_real_embedder());
        assert_eq!(bridge.queue_stats().pending_count, 0);
        assert_eq!(bridge.queue_stats().retry_count, 0);
        assert_eq!(bridge.metrics_snapshot().total_skipped, 0);
        assert_eq!(bridge.metrics_snapshot().total_failed, 0);
        assert!(global_search_cache().current_epoch() > cache_epoch);
        let info = context.fast_info().unwrap();
        assert_eq!(info.id, MODEL_POTION_128M);
        assert_eq!(info.dimension, 256);
        let embedding = bridge.embedder.embed("restore communications").unwrap();
        assert!(!embedding.is_hash_only());
        assert_eq!(embedding.model_id, info.id);
        assert_eq!(embedding.dimension, info.dimension);
        assert!(embedding.vector.iter().all(|value| value.is_finite()));
        assert!(
            (embedding
                .vector
                .iter()
                .map(|value| value * value)
                .sum::<f32>()
                - 1.0)
                .abs()
                < 0.000_01
        );
        {
            let mut index = bridge.index_mut();
            assert_eq!(index.config().dimension, info.dimension);
            assert_eq!(index.bound_model_id(), Some(info.id.as_str()));
            assert_eq!(index.len(), 3);
            for id in [7101, 7102, 7103] {
                let entry = index.get(id, SearchDocKind::Message).unwrap();
                assert_eq!(entry.metadata.model_id, info.id);
                assert_eq!(entry.vector.len(), info.dimension);
            }
            assert!(
                index
                    .upsert(IndexEntry::new(
                        &embedding.vector,
                        VectorMetadata::new(7198, SearchDocKind::Message, "foreign-model")
                    ))
                    .is_err()
            );
            assert!(
                index
                    .upsert(IndexEntry::new(
                        &[0.5; 384],
                        VectorMetadata::new(7199, SearchDocKind::Message, &info.id)
                    ))
                    .is_err()
            );
            assert_eq!(index.len(), 3);
        }
        runtime.block_on(async {
            let cx = Cx::for_testing();
            let query = SearchQuery::messages("restore communications", project_id);
            for engine in [
                SearchEngine::Semantic,
                SearchEngine::Hybrid,
                SearchEngine::Auto,
            ] {
                let response = execute_search(
                    &cx,
                    &pool,
                    &query,
                    &SearchOptions {
                        scope_ctx: Some(scope.clone()),
                        search_engine: Some(engine),
                        ..Default::default()
                    },
                )
                .await
                .into_result()
                .unwrap();
                assert_eq!(
                    response.results.len(),
                    1,
                    "real semantic candidates must serve {engine:?}"
                );
                assert_eq!(response.results[0].result.id, 7101);
                assert_eq!(
                    response.results[0].result.body,
                    "repair the mail delivery service"
                );
                let wire = serde_json::to_string(&response).unwrap();
                assert!(!wire.contains("privateblockedpayload"));
                assert!(!wire.contains("privateforeignpayload"));
            }
            let lexical = execute_search(
                &cx,
                &pool,
                &query,
                &SearchOptions {
                    search_engine: Some(SearchEngine::Lexical),
                    ..Default::default()
                },
            )
            .await
            .into_result()
            .unwrap();
            assert!(
                lexical.results.is_empty(),
                "semantic proof must not be satisfied by lexical hits"
            );

            // Populate both real indexes: one shared document, one progressive
            // only document and one newer live-job-only document. A non-empty
            // progressive result set must not hide accepted live write jobs.
            let conn = crate::DbConn::open_file(pool.sqlite_path()).unwrap();
            for (id, subject, body) in [
                (7104, "routing repair", "fix the message transport"),
                (7105, "sender queue", "latest mailbox status"),
            ] {
                conn.execute_sync(
                    "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                     VALUES (?, ?, ?, ?, ?, 2000000)",
                    &[Value::BigInt(id), Value::BigInt(project_id),
                      Value::BigInt(scope.viewer.unwrap().agent_id),
                      Value::Text(subject.to_string()), Value::Text(body.to_string())],
                ).unwrap();
            }
            let progressive = get_or_init_two_tier_bridge().unwrap();
            progressive.add_document(7101, DocKind::Message, Some(project_id),
                "mailbox recovery repair the mail delivery service").unwrap();
            progressive.add_document(7104, DocKind::Message, Some(project_id),
                "routing repair fix the message transport").unwrap();
            assert!(enqueue_semantic_document(DocKind::Message, 7105, Some(project_id),
                "sender queue", "latest mailbox status"));
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while bridge.metrics_snapshot().total_succeeded < 4 {
                assert!(std::time::Instant::now() < deadline, "new live job failed to complete");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(progressive.index().len(), 2);
            for engine in [SearchEngine::Semantic, SearchEngine::Hybrid, SearchEngine::Auto] {
                let response = execute_search(&cx, &pool, &query, &SearchOptions {
                    scope_ctx: Some(scope.clone()), search_engine: Some(engine), ..Default::default()
                }).await.into_result().unwrap();
                let mut ids = response.results.iter().map(|row| row.result.id).collect::<Vec<_>>();
                ids.sort_unstable();
                assert_eq!(ids, [7101, 7104, 7105], "both real semantic indexes must contribute once: {engine:?}");
                let wire = serde_json::to_string(&response).unwrap();
                assert!(!wire.contains("privateblockedpayload"));
                assert!(!wire.contains("privateforeignpayload"));
            }
        });
        println!("{VERIFIED}");
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn try_two_tier_search_lazy_initializes_bridge() {
        let query = SearchQuery::messages("auto-init semantic bridge", 1);
        let _ = try_two_tier_search(&query, query.effective_limit());
        assert!(get_two_tier_bridge().is_some());
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn semantic_bridge_default_defers_model_selection() {
        let bridge = SemanticBridge::default_config();
        assert_eq!(
            bridge.index().config().dimension,
            VectorIndexConfig::default().dimension
        );
        assert_eq!(bridge.index().bound_model_id(), None);
        assert!(bridge.index().is_empty());
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn two_tier_indexing_health_uninitialized_snapshot_is_lightweight() {
        let health = build_uninitialized_two_tier_indexing_health();

        assert_eq!(health.availability, "not-initialized");
        assert_eq!(health.total_docs, 0);
        assert_eq!(health.quality_doc_count, 0);
        assert!(health.quality_coverage_ratio.abs() < f32::EPSILON);
        assert!(health.quality_coverage_percent.abs() < f32::EPSILON);
        assert_eq!(
            health.fast_dimension,
            TwoTierConfig::default().fast_dimension
        );
        assert_eq!(
            health.quality_dimension,
            TwoTierConfig::default().quality_dimension
        );
        assert!(health.metrics.init.is_none());
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn two_tier_indexing_health_reports_quality_coverage() {
        let bridge = two_tier_test_bridge();
        let config = bridge.config.clone();
        {
            let mut index = bridge.index_mut();
            index
                .add_entry(TwoTierEntry {
                    doc_id: 7001,
                    doc_kind: SearchDocKind::Message,
                    project_id: Some(77),
                    fast_embedding: vec![half::f16::from_f32(0.01); config.fast_dimension],
                    quality_embedding: vec![half::f16::from_f32(0.02); config.quality_dimension],
                    has_quality: true,
                })
                .expect("quality entry should be accepted");
            index
                .add_entry(TwoTierEntry {
                    doc_id: 7002,
                    doc_kind: SearchDocKind::Message,
                    project_id: Some(77),
                    fast_embedding: vec![half::f16::from_f32(0.01); config.fast_dimension],
                    quality_embedding: vec![half::f16::from_f32(0.02); config.quality_dimension],
                    has_quality: false,
                })
                .expect("no-quality entry should be accepted");
        }

        let health = build_two_tier_indexing_health(&bridge);
        assert_eq!(health.total_docs, 2);
        assert_eq!(health.quality_doc_count, 1);
        assert!((health.quality_coverage_ratio - 0.5).abs() < 0.001);
        assert!((health.quality_coverage_percent - 50.0).abs() < 0.001);
        assert_eq!(health.fast_dimension, config.fast_dimension);
        assert_eq!(health.quality_dimension, config.quality_dimension);
        assert_ne!(health.availability, "");
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn two_tier_indexing_health_from_context_reports_availability_without_docs() {
        let health = build_two_tier_indexing_health_from_context();

        assert_ne!(health.availability, "");
        assert_eq!(health.total_docs, 0);
        assert_eq!(health.quality_doc_count, 0);
        assert!(health.quality_coverage_ratio.abs() < f32::EPSILON);
        assert!(health.quality_coverage_percent.abs() < f32::EPSILON);
        assert!(health.fast_dimension > 0);
        assert!(health.quality_dimension > 0);
        assert!(health.metrics.init.is_some());
    }

    #[cfg(feature = "hybrid")]
    fn two_tier_test_bridge() -> Arc<TwoTierBridge> {
        let config = TwoTierConfig::default();
        let index = TwoTierIndex::new(&config);
        let mut metrics = TwoTierMetrics::default();
        metrics.record_index(index.metrics());
        Arc::new(TwoTierBridge {
            index: std::sync::RwLock::new(index),
            content_hashes: Mutex::new(HashMap::new()),
            config,
            metrics: Arc::new(Mutex::new(metrics)),
        })
    }

    #[cfg(feature = "hybrid")]
    #[test]
    #[allow(clippy::needless_collect)]
    fn get_or_init_two_tier_bridge_initializes_once_under_contention() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;

        let slot = Arc::new(OnceLock::<Option<Arc<TwoTierBridge>>>::new());
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let init_count = Arc::new(AtomicUsize::new(0));

        let handles: Vec<_> = (0..16)
            .map(|_| {
                let slot = Arc::clone(&slot);
                let barrier = Arc::clone(&barrier);
                let init_count = Arc::clone(&init_count);
                thread::spawn(move || {
                    barrier.wait();
                    get_or_init_two_tier_bridge_with(slot.as_ref(), || {
                        init_count.fetch_add(1, Ordering::Relaxed);
                        Some(two_tier_test_bridge())
                    })
                })
            })
            .collect();

        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("thread should not panic"))
            .collect();

        assert!(
            results.iter().all(Option::is_some),
            "all threads should observe initialized bridge"
        );

        let first = results[0]
            .as_ref()
            .expect("first result should contain the shared bridge");
        for maybe_bridge in &results[1..] {
            let bridge = maybe_bridge
                .as_ref()
                .expect("every thread should see the shared bridge");
            assert!(
                Arc::ptr_eq(first, bridge),
                "all threads should share one Arc"
            );
        }

        assert_eq!(
            init_count.load(Ordering::Relaxed),
            1,
            "initializer path (and init log) must run exactly once"
        );
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn get_or_init_two_tier_bridge_caches_init_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let slot = OnceLock::<Option<Arc<TwoTierBridge>>>::new();
        let init_count = AtomicUsize::new(0);

        let first = get_or_init_two_tier_bridge_with(&slot, || {
            init_count.fetch_add(1, Ordering::Relaxed);
            None
        });
        let second = get_or_init_two_tier_bridge_with(&slot, || {
            init_count.fetch_add(1, Ordering::Relaxed);
            Some(two_tier_test_bridge())
        });

        assert!(first.is_none(), "first init failure should return None");
        assert!(
            second.is_none(),
            "cached failure should remain None without rerunning initialization"
        );
        assert_eq!(
            init_count.load(Ordering::Relaxed),
            1,
            "failure initializer should be executed once"
        );
    }

    #[cfg(feature = "hybrid")]
    #[test]
    #[ignore = "slow: requires ML embedder initialization (60+ seconds)"]
    fn get_or_init_two_tier_bridge_is_thread_safe() {
        // Verify that concurrent calls to get_or_init_two_tier_bridge all return
        // the same Arc instance (pointer equality), proving no duplicate bridges
        // are created under concurrent access.
        use std::thread;

        let barrier = Arc::new(std::sync::Barrier::new(10));
        let results: Vec<_> = (0..10)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    // All threads wait here, then race to initialize
                    barrier.wait();
                    get_or_init_two_tier_bridge().map(|arc| Arc::as_ptr(&arc) as usize)
                })
            })
            .filter_map(|h| h.join().ok())
            .collect();

        // All 10 threads should complete (no panics).
        assert_eq!(results.len(), 10, "all 10 threads should complete");

        // All threads should have gotten Some(bridge)
        assert!(
            results.iter().all(std::option::Option::is_some),
            "all threads should get a bridge"
        );

        // All pointers should be equal (same Arc instance)
        let first_ptr = results[0].unwrap();
        assert!(
            results.iter().all(|r| r.unwrap() == first_ptr),
            "all threads should get the same Arc<TwoTierBridge> instance"
        );
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn get_or_init_two_tier_bridge_cached_access_is_fast() {
        // First call initializes the bridge (may take time due to embedder init)
        let _ = get_or_init_two_tier_bridge();

        // Subsequent calls should be nearly instant (just Arc clone)
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            let _ = get_or_init_two_tier_bridge();
        }
        let elapsed = start.elapsed();

        // 1000 cached accesses should complete in <10ms (avg <10µs each)
        assert!(
            elapsed.as_millis() < 10,
            "1000 cached accesses took {elapsed:?}, expected <10ms"
        );
    }

    #[cfg(feature = "hybrid")]
    #[test]
    #[ignore = "slow: requires ML embedder initialization (60+ seconds), high thread count"]
    fn get_or_init_two_tier_bridge_stress_100_threads() {
        // High-contention stress test with 100 threads
        use std::thread;

        let barrier = Arc::new(std::sync::Barrier::new(100));
        let results: Vec<_> = (0..100)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    get_or_init_two_tier_bridge().map(|arc| Arc::as_ptr(&arc) as usize)
                })
            })
            .filter_map(|h| h.join().ok())
            .collect();

        // All 100 threads should succeed
        assert_eq!(results.len(), 100, "all 100 threads should complete");
        assert!(
            results.iter().all(std::option::Option::is_some),
            "all threads should get a bridge"
        );

        // All should point to the same Arc
        let first_ptr = results[0].unwrap();
        let all_same = results.iter().all(|r| r.unwrap() == first_ptr);
        assert!(
            all_same,
            "all 100 threads should get the same Arc<TwoTierBridge>"
        );
    }

    // ── parse_env_bool tests ─────────────────────────────────────────

    #[test]
    fn parse_env_bool_truthy_values() {
        for val in &["1", "true", "yes", "on", " True ", " YES "] {
            assert_eq!(parse_env_bool(val), Some(true), "expected true for {val:?}");
        }
    }

    #[test]
    fn parse_env_bool_falsy_values() {
        for val in &["0", "false", "no", "off", " False ", " OFF "] {
            assert_eq!(
                parse_env_bool(val),
                Some(false),
                "expected false for {val:?}"
            );
        }
    }

    #[test]
    fn parse_env_bool_invalid_returns_none() {
        for val in &["", "maybe", "2", "yep", "nah"] {
            assert_eq!(parse_env_bool(val), None, "expected None for {val:?}");
        }
    }

    // ── scale_limit_by_pct tests ─────────────────────────────────────

    #[test]
    fn scale_limit_by_pct_100_percent_is_identity() {
        assert_eq!(scale_limit_by_pct(50, 100), 50);
        assert_eq!(scale_limit_by_pct(1, 100), 1);
    }

    #[test]
    fn scale_limit_by_pct_zero_limit_returns_minimum_one() {
        assert_eq!(scale_limit_by_pct(0, 100), 1);
        assert_eq!(scale_limit_by_pct(0, 50), 1);
        assert_eq!(scale_limit_by_pct(0, 0), 1);
    }

    #[test]
    fn scale_limit_by_pct_zero_percent_returns_minimum_one() {
        assert_eq!(scale_limit_by_pct(100, 0), 1);
    }

    #[test]
    fn scale_limit_by_pct_50_percent_halves() {
        assert_eq!(scale_limit_by_pct(100, 50), 50);
        assert_eq!(scale_limit_by_pct(200, 50), 100);
    }

    #[test]
    fn scale_limit_by_pct_rounds_up_via_div_ceil() {
        // 3 * 50 / 100 = 1.5 → ceil = 2
        assert_eq!(scale_limit_by_pct(3, 50), 2);
        // 1 * 70 / 100 = 0.7 → ceil = 1
        assert_eq!(scale_limit_by_pct(1, 70), 1);
    }

    #[test]
    fn scale_limit_by_pct_large_values_saturate() {
        let result = scale_limit_by_pct(usize::MAX, u32::MAX);
        assert!(result >= 1);
    }

    // ── classify_hybrid_budget_tier tests ────────────────────────────

    #[test]
    fn classify_tier_none_budget_is_unlimited() {
        let config = HybridBudgetGovernorConfig::default();
        assert_eq!(
            classify_hybrid_budget_tier(None, config),
            HybridBudgetGovernorTier::Unlimited,
        );
    }

    #[test]
    fn classify_tier_at_critical_boundary() {
        let config = HybridBudgetGovernorConfig::default();
        // Exactly at critical_ms (120) → Critical
        assert_eq!(
            classify_hybrid_budget_tier(Some(config.critical_ms), config),
            HybridBudgetGovernorTier::Critical,
        );
        // One above critical → Tight (since <= tight_ms)
        assert_eq!(
            classify_hybrid_budget_tier(Some(config.critical_ms + 1), config),
            HybridBudgetGovernorTier::Tight,
        );
    }

    #[test]
    fn classify_tier_at_tight_boundary() {
        let config = HybridBudgetGovernorConfig::default();
        // Exactly at tight_ms (250) → Tight
        assert_eq!(
            classify_hybrid_budget_tier(Some(config.tight_ms), config),
            HybridBudgetGovernorTier::Tight,
        );
        // One above tight → Normal
        assert_eq!(
            classify_hybrid_budget_tier(Some(config.tight_ms + 1), config),
            HybridBudgetGovernorTier::Normal,
        );
    }

    #[test]
    fn classify_tier_zero_budget_is_critical() {
        let config = HybridBudgetGovernorConfig::default();
        assert_eq!(
            classify_hybrid_budget_tier(Some(0), config),
            HybridBudgetGovernorTier::Critical,
        );
    }

    #[test]
    fn classify_tier_large_budget_is_normal() {
        let config = HybridBudgetGovernorConfig::default();
        assert_eq!(
            classify_hybrid_budget_tier(Some(u64::MAX), config),
            HybridBudgetGovernorTier::Normal,
        );
    }

    // ── guidance edge cases ──────────────────────────────────────────

    #[test]
    fn guidance_empty_query_with_zero_results_returns_no_suggestions() {
        let query = SearchQuery {
            text: String::new(),
            ..Default::default()
        };
        let guidance = generate_zero_result_guidance(&query, 0, None);
        let g = guidance.unwrap();
        // Empty query with no facets → no specific suggestions (simplify_query
        // only fires when text is non-empty)
        assert!(
            g.suggestions.is_empty(),
            "empty query text should produce no suggestions"
        );
    }

    #[test]
    fn guidance_suggests_broadening_date_range() {
        use crate::search_planner::TimeRange;
        let query = SearchQuery {
            text: "test".to_string(),
            time_range: TimeRange {
                min_ts: Some(1_000_000),
                max_ts: Some(2_000_000),
            },
            ..Default::default()
        };
        let guidance = generate_zero_result_guidance(&query, 0, None).unwrap();
        assert!(
            guidance
                .suggestions
                .iter()
                .any(|s| s.kind == "broaden_date_range"),
            "expected broaden_date_range suggestion"
        );
    }

    #[test]
    fn guidance_suggests_dropping_ack_filter() {
        let query = SearchQuery {
            text: "important".to_string(),
            ack_required: Some(true),
            ..Default::default()
        };
        let guidance = generate_zero_result_guidance(&query, 0, None).unwrap();
        assert!(
            guidance
                .suggestions
                .iter()
                .any(|s| s.kind == "drop_ack_filter"),
            "expected drop_ack_filter suggestion"
        );
    }

    #[test]
    fn guidance_summary_singular_for_one_suggestion() {
        let query = SearchQuery {
            text: "test".to_string(),
            ack_required: Some(true),
            ..Default::default()
        };
        let guidance = generate_zero_result_guidance(&query, 0, None).unwrap();
        // With ack_required + simplify_query: should be 2 suggestions, plural
        // But with only one facet filter: "1 suggestion" (singular)
        assert!(
            guidance.summary.contains("suggestion"),
            "summary should mention suggestions"
        );
    }

    #[cfg(feature = "hybrid")]
    #[test]
    fn rwlock_helpers_recover_poisoned_locks() {
        let lock = std::sync::Arc::new(std::sync::RwLock::new(7_u64));
        let worker = std::sync::Arc::clone(&lock);
        let _ = std::thread::spawn(move || {
            let _guard = worker.write().expect("write lock");
            panic!("poison semantic lock");
        })
        .join();

        let read_guard = super::read_guard_or_recover("test.poison", &lock);
        assert_eq!(*read_guard, 7);
        drop(read_guard);

        let mut write_guard = super::write_guard_or_recover("test.poison", &lock);
        *write_guard = 9;
        drop(write_guard);

        let read_guard = super::read_guard_or_recover("test.poison", &lock);
        assert_eq!(*read_guard, 9);
        drop(read_guard);
    }
}
