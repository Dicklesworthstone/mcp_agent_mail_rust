//! Search V3 bridge: routes search queries to Tantivy
//!
//! This module provides the integration layer between the existing search pipeline
//! (FTS5-based `search_planner` + `search_service`) and the Tantivy-based
//! search engine in `mcp-agent-mail-search-core`.

use std::collections::{BTreeSet, HashMap};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, TryLockError};

use crate::query_assistance::{LexicalParser, ParseOutcome, extract_terms};
use crate::search_filter_compiler::compile_filters;
use crate::search_response::{self as lexical_response, ResponseConfig};
use crate::tantivy_schema::{FieldHandles, build_schema, register_tokenizer};
use mcp_agent_mail_core::metrics::global_metrics;
use mcp_agent_mail_core::search_types::{DateRange, ImportanceFilter, SearchFilter, SearchResults};
use sha2::{Digest, Sha256};
use sqlmodel_core::Value;
use tantivy::Order;
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{AllQuery, BooleanQuery, Query, RangeQuery, TermQuery};
use tantivy::schema::IndexRecordOption;
use tantivy::{Index, IndexReader, ReloadPolicy, Term};

use crate::DbConn;
use crate::queries::UNKNOWN_SENDER_DISPLAY;
use crate::search_planner::{
    Direction, DocKind, Importance, SearchCursor, SearchQuery as PlannerQuery,
    SearchResult as PlannerResult,
};

/// Bridge between the Tantivy search engine and the planner query/result types.
pub struct TantivyBridge {
    index: Index,
    /// Lazily-created, retained index writer (GH#239).
    ///
    /// Every Tantivy writer owns its own indexing worker + segment-merge
    /// threads. Opening and dropping a fresh writer for each indexed message
    /// re-spawns those workers per write, which turns a busy mailbox into a
    /// merge-worker storm. The writer is created on first write, bounded to a
    /// single worker thread, reused for the bridge's lifetime, and dropped on
    /// any write failure so uncommitted operations cannot ride along with a
    /// later caller's commit. Read-only bridge uses never create it.
    writer: Mutex<Option<tantivy::IndexWriter>>,
    /// Covers the whole source operation, including the marker written after
    /// a Tantivy commit. The writer mutex alone ends too early to protect that
    /// publication or candidate retrieval from another local source.
    source_operation: Mutex<()>,
    /// Single-flight search catch-up (br-ekdk1): catch-ups begun under
    /// `source_operation`, and the start number of the latest one that
    /// finished. A search that arrived when `catch_ups_started` was A may skip
    /// its own catch-up once `catch_up_completed > A`: that catch-up opened
    /// its snapshot after the search began, so it indexed every write that
    /// completed before the search.
    catch_ups_started: AtomicU64,
    catch_up_completed: AtomicU64,
    backfill_in_progress: AtomicBool,
    // Concurrent readiness readers share each proof. A writer still excludes
    // them, and none of the reads on the request path waits for publication.
    verified_source: RwLock<Option<ObservedLexicalSource>>,
    /// Usable generation proof, distinct from exact current-revision coverage.
    available_source: RwLock<Option<ObservedLexicalSource>>,
    /// Last source revision seen by this process. A marker refreshed by a
    /// different process cannot invalidate this process's result cache.
    observed_source: RwLock<Option<ObservedLexicalSource>>,
    /// Private snapshot indexes cannot publish shared markers, cache epochs or
    /// live-index health metrics, regardless of their storage backend.
    publish_source_state: bool,
    handles: FieldHandles,
    index_dir: PathBuf,
}

impl TantivyBridge {
    /// Inspect existing index metadata without creating an index, writer or backfill.
    ///
    /// # Errors
    /// Returns an error when Tantivy cannot open the index metadata.
    pub fn check_metadata(index_dir: &Path) -> tantivy::Result<()> {
        Index::open_in_dir(index_dir).map(drop)
    }

    /// Open or create a Tantivy index at the given directory.
    ///
    /// If the directory doesn't exist, it will be created.
    /// If an index already exists, it will be opened.
    pub fn open(index_dir: &Path) -> Result<Self, String> {
        Self::open_scoped(index_dir, true)
    }

    fn open_scoped(index_dir: &Path, publish_source_state: bool) -> Result<Self, String> {
        let (schema, handles) = build_schema();

        let index = if index_dir.join("meta.json").exists() {
            Index::open_in_dir(index_dir)
                .map_err(|e| format!("failed to open Tantivy index: {e}"))?
        } else {
            std::fs::create_dir_all(index_dir)
                .map_err(|e| format!("failed to create index dir: {e}"))?;
            Index::create_in_dir(index_dir, schema)
                .map_err(|e| format!("failed to create Tantivy index: {e}"))?
        };

        register_tokenizer(&index);
        if publish_source_state {
            let doc_count =
                manual_index_reader(&index).map_or(0, |reader| reader.searcher().num_docs());
            let index_size_bytes = measure_index_dir_bytes(index_dir);
            global_metrics()
                .search
                .update_index_health(index_size_bytes, doc_count);
        }

        Ok(Self {
            index,
            writer: Mutex::new(None),
            source_operation: Mutex::new(()),
            catch_ups_started: AtomicU64::new(0),
            catch_up_completed: AtomicU64::new(0),
            backfill_in_progress: AtomicBool::new(false),
            verified_source: RwLock::new(None),
            available_source: RwLock::new(None),
            observed_source: RwLock::new(None),
            publish_source_state,
            handles,
            index_dir: index_dir.to_owned(),
        })
    }

    /// Create an in-memory index for tests.
    #[cfg(test)]
    #[must_use]
    pub fn in_memory() -> Self {
        let (schema, handles) = build_schema();
        let index = Index::create_in_ram(schema);
        register_tokenizer(&index);
        Self {
            index,
            writer: Mutex::new(None),
            source_operation: Mutex::new(()),
            catch_ups_started: AtomicU64::new(0),
            catch_up_completed: AtomicU64::new(0),
            backfill_in_progress: AtomicBool::new(false),
            verified_source: RwLock::new(None),
            available_source: RwLock::new(None),
            observed_source: RwLock::new(None),
            publish_source_state: false,
            handles,
            index_dir: PathBuf::new(),
        }
    }

    /// Get a reference to the underlying Tantivy `Index`.
    #[must_use]
    pub const fn index(&self) -> &Index {
        &self.index
    }

    /// Get the field handles.
    #[must_use]
    pub const fn handles(&self) -> &FieldHandles {
        &self.handles
    }

    /// Get the index directory path.
    #[must_use]
    pub fn index_dir(&self) -> &Path {
        &self.index_dir
    }

    /// A source scan may be startup work or an interactive catch-up.
    #[must_use]
    pub fn backfill_in_progress(&self) -> bool {
        self.backfill_in_progress.load(Ordering::Acquire)
    }

    pub(crate) fn source_is_verified(&self, path: &str, generation: Option<&str>) -> bool {
        let Ok(observed) = self.observed_source.try_read() else {
            return false;
        };
        let Ok(verified) = self.verified_source.try_read() else {
            return false;
        };
        verified.as_ref().is_some_and(|source| {
            source.path == path
                && source.generation.as_deref() == generation
                && observed.as_ref() == Some(source)
        })
    }

    /// A usable generation is not a freshness claim. A possible append tail
    /// still needs the ordinary row-delta, watermark and publication checks;
    /// INSERT OR REPLACE and late commits can require repair.
    pub(crate) fn source_is_available(&self, path: &str, generation: Option<&str>) -> bool {
        let Ok(observed) = self.observed_source.try_read() else {
            return false;
        };
        let Ok(available) = self.available_source.try_read() else {
            return false;
        };
        let (Some(current), Some(indexed)) = (observed.as_ref(), available.as_ref()) else {
            return false;
        };
        current.path == path
            && current.generation.as_deref() == generation
            && current.same_generation_as(indexed)
            && match (current.clock, indexed.clock) {
                (Some(current_clock), Some(indexed_clock)) => {
                    if current.memory {
                        current_clock == indexed_clock
                    } else {
                        current_clock.revision >= indexed_clock.revision
                            && current_clock.rewrite_revision == indexed_clock.rewrite_revision
                    }
                }
                _ => false,
            }
    }

    pub(crate) fn revoke_source_proof_for(&self, path: &str, generation: Option<&str>) {
        let observed = self
            .observed_source
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if observed
            .as_ref()
            .is_some_and(|source| source.path == path && source.generation.as_deref() == generation)
        {
            // Keep observation locked through revocation: the same Arc may
            // be rebound to another mailbox in the same index directory.
            self.revoke_source_proof();
        }
    }

    pub(crate) fn revoke_source_proof(&self) {
        *self
            .verified_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .available_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Execute a search using the planner query types.
    ///
    /// Converts the planner `SearchQuery` to Tantivy-native queries,
    /// executes the search, and converts results back to `SearchResult`.
    #[must_use]
    pub fn search(&self, query: &PlannerQuery) -> Vec<PlannerResult> {
        self.search_inner(query, false).unwrap_or_default()
    }

    fn search_inner(
        &self,
        query: &PlannerQuery,
        canonical_candidates: bool,
    ) -> Result<Vec<PlannerResult>, String> {
        let importance_plan = build_importance_filter_plan(query);
        let filter = build_search_filter(query, &importance_plan);
        let compiled = compile_filters(&filter, &self.handles);

        // Build text query
        let parser = LexicalParser::with_defaults(self.handles.subject, self.handles.body)
            .with_text_fields(query.text_fields);
        let outcome = parser.parse(&self.index, &query.text);

        let text_query: Box<dyn Query> = match outcome {
            ParseOutcome::Parsed(q) | ParseOutcome::Fallback { query: q, .. } => q,
            ParseOutcome::Empty => {
                // Only an absent text constraint means a filter-only search.
                // An unsearchable expression must not silently broaden into
                // every message that matches the project or other facets.
                if !query.text.trim().is_empty() || compiled.is_empty() {
                    return Ok(Vec::new());
                }
                Box::new(AllQuery)
            }
        };

        let final_query = compiled.apply_to(text_query);

        // Live service calls hydrate and authorize these IDs from SQLite.
        // An exact filter must precede top-K truncation. Keep the rich path
        // for index-only callers and filters needing metadata after retrieval.
        if canonical_candidates && !importance_plan.needs_post_filter {
            let cursor = query.cursor.as_deref().and_then(SearchCursor::decode);
            return lexical_response::collect_message_candidates(
                &self.index,
                &*final_query,
                &self.handles,
                query.effective_limit(),
                cursor.as_ref(),
            )
            .map(|candidates| {
                candidates
                    .into_iter()
                    .map(|(id, score)| PlannerResult {
                        doc_kind: query.doc_kind,
                        id,
                        score: Some(score),
                        ..PlannerResult::default()
                    })
                    .collect()
            })
            .map_err(|error| format!("lexical candidate collection failed: {error}"));
        }

        // Extract terms for snippets
        let terms = extract_terms(&query.text);

        // Execute
        let limit = query.effective_limit();
        let cursor = query.cursor.as_deref().and_then(SearchCursor::decode);
        let config = ResponseConfig::default();
        let mut fetch_limit = if importance_plan.needs_post_filter {
            limit.saturating_mul(4).max(limit).max(16)
        } else {
            limit
        };
        let max_fetch_limit = limit.saturating_mul(16).max(fetch_limit).max(64);

        loop {
            let results = lexical_response::execute_search_with_cursor(
                &self.index,
                &*final_query,
                &self.handles,
                &terms,
                fetch_limit,
                cursor.as_ref(),
                query.explain,
                &config,
            );

            let mut planner_results = convert_results(&results, query.doc_kind);
            if let Some(allowed) = importance_plan.exact_importances.as_ref() {
                planner_results.retain(|result| {
                    result
                        .importance
                        .as_deref()
                        .is_some_and(|importance| allowed.contains(importance))
                });
            }
            if planner_results.len() >= limit
                || !importance_plan.needs_post_filter
                || results.hits.len() < fetch_limit
                || fetch_limit >= max_fetch_limit
            {
                planner_results.truncate(limit);
                return Ok(planner_results);
            }
            fetch_limit = fetch_limit.saturating_mul(2).min(max_fetch_limit);
        }
    }
}

fn manual_index_reader(index: &Index) -> tantivy::Result<IndexReader> {
    index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
}

fn measure_index_dir_bytes(index_dir: &Path) -> u64 {
    if !index_dir.is_dir() {
        return 0;
    }

    let mut stack = vec![index_dir.to_path_buf()];
    let mut total = 0_u64;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportanceFilterPlan {
    filter: Option<ImportanceFilter>,
    exact_importances: Option<BTreeSet<&'static str>>,
    needs_post_filter: bool,
}

fn build_importance_filter_plan(query: &PlannerQuery) -> ImportanceFilterPlan {
    if query.importance.is_empty() {
        return ImportanceFilterPlan {
            filter: None,
            exact_importances: None,
            needs_post_filter: false,
        };
    }

    let exact_importances: BTreeSet<&'static str> = query
        .importance
        .iter()
        .copied()
        .map(Importance::as_str)
        .collect();
    let has_urgent = exact_importances.contains("urgent");
    let has_high = exact_importances.contains("high");
    let has_normal = exact_importances.contains("normal");
    let has_low = exact_importances.contains("low");

    let filter = if has_urgent && !has_high && !has_normal && !has_low {
        Some(ImportanceFilter::Urgent)
    } else if has_high && !has_normal && !has_low {
        // High alone or High + Urgent both map to High (adjacent upper levels).
        Some(ImportanceFilter::High)
    } else if has_normal && !has_high && !has_urgent && !has_low {
        Some(ImportanceFilter::Normal)
    } else if has_low && !has_high && !has_urgent && !has_normal {
        Some(ImportanceFilter::Low)
    } else {
        None
    };
    let needs_post_filter = match filter {
        Some(ImportanceFilter::Urgent | ImportanceFilter::Normal | ImportanceFilter::Low) => false,
        Some(ImportanceFilter::High) => !has_urgent,
        Some(ImportanceFilter::Any) | None => true,
    };

    ImportanceFilterPlan {
        filter,
        exact_importances: Some(exact_importances),
        needs_post_filter,
    }
}

/// Convert a planner `SearchQuery` to search-core `SearchFilter`.
fn build_search_filter(
    query: &PlannerQuery,
    importance_plan: &ImportanceFilterPlan,
) -> SearchFilter {
    let mut filter = SearchFilter::default();

    // Project scope
    if let Some(pid) = query.project_id {
        filter.project_id = Some(pid);
    }

    // Only pure outbox queries can enforce agent_name at lexical-filter time.
    if let Some(ref agent) = query.agent_name
        && matches!(query.doc_kind, DocKind::Message | DocKind::Thread)
        && matches!(query.direction, Some(Direction::Outbox))
    {
        filter.sender = Some(agent.clone());
    }

    // Thread ID
    if let Some(ref tid) = query.thread_id {
        filter.thread_id = Some(tid.clone());
    }

    // Importance levels → filter
    filter.importance = importance_plan.filter;

    // Threads are a view over mailbox messages, just as in the SQL planner.
    // Backfill stores those rows as message documents; there is no separate
    // thread document to retrieve. Keep the requested kind on the results,
    // but apply message filters before collecting the candidate page.
    let doc_kind = match query.doc_kind {
        DocKind::Message | DocKind::Thread => mcp_agent_mail_core::DocKind::Message,
        DocKind::Agent => mcp_agent_mail_core::DocKind::Agent,
        DocKind::Project => mcp_agent_mail_core::DocKind::Project,
    };
    filter.doc_kind = Some(doc_kind);

    // Time range → date range
    if !query.time_range.is_empty() {
        filter.date_range = Some(DateRange {
            start: query.time_range.min_ts,
            end: query.time_range.max_ts,
        });
    }

    filter
}

/// Convert search-core results back to planner `SearchResult` format.
fn convert_results(results: &SearchResults, doc_kind: DocKind) -> Vec<PlannerResult> {
    results
        .hits
        .iter()
        .map(|hit| {
            let importance = hit
                .metadata
                .get("importance")
                .and_then(|v| v.as_str())
                .map(String::from);
            let thread_id = hit
                .metadata
                .get("thread_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            let from_agent = hit
                .metadata
                .get("sender")
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(String::from)
                .or_else(|| Some(UNKNOWN_SENDER_DISPLAY.to_string()));
            let created_ts = hit
                .metadata
                .get("created_ts")
                .and_then(serde_json::Value::as_i64);
            let subject = hit
                .metadata
                .get("subject")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            PlannerResult {
                doc_kind,
                id: hit.doc_id,
                project_id: hit
                    .metadata
                    .get("project_id")
                    .and_then(serde_json::Value::as_i64),
                title: subject,
                body: hit.snippet.clone().unwrap_or_default(),
                score: Some(hit.score),
                importance,
                ack_required: None, // not in Tantivy index
                created_ts,
                thread_id,
                from_agent,
                redacted: false,
                redaction_reason: None,
                ..PlannerResult::default()
            }
        })
        .collect()
}

// ── Global bridge (lazy singleton) ──────────────────────────────────────

static BRIDGE: OnceLock<RwLock<Option<Arc<TantivyBridge>>>> = OnceLock::new();

fn bridge_slot() -> &'static RwLock<Option<Arc<TantivyBridge>>> {
    BRIDGE.get_or_init(|| RwLock::new(None))
}

fn same_index_dir(lhs: &Path, rhs: &Path) -> bool {
    match (lhs.canonicalize(), rhs.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => lhs == rhs,
    }
}

/// Initialize the global Tantivy bridge.
///
/// Should be called once at startup when `SearchEngine::Tantivy` or `Shadow`
/// is configured. Returns `Ok(())` on success.
pub fn init_bridge(index_dir: &Path) -> Result<(), String> {
    use crate::search_cache::WarmResource;
    use crate::search_service::{record_warmup, record_warmup_failure, record_warmup_start};

    record_warmup_start(WarmResource::LexicalIndex);
    let warmup_timer = std::time::Instant::now();
    if let Some(existing) = get_bridge() {
        if same_index_dir(existing.index_dir(), index_dir) {
            record_warmup(WarmResource::LexicalIndex, warmup_timer.elapsed());
            return Ok(());
        }
        let error = format!(
            "search bridge already initialized for {}; refusing to reinitialize for {}",
            existing.index_dir().display(),
            index_dir.display()
        );
        record_warmup_failure(WarmResource::LexicalIndex, &error);
        return Err(error);
    }
    let bridge = match TantivyBridge::open(index_dir) {
        Ok(b) => b,
        Err(e) => {
            record_warmup_failure(WarmResource::LexicalIndex, &e);
            return Err(e);
        }
    };
    let slot = bridge_slot();
    let mut guard = slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = guard.as_ref() {
        if same_index_dir(existing.index_dir(), index_dir) {
            drop(guard);
            record_warmup(WarmResource::LexicalIndex, warmup_timer.elapsed());
            return Ok(());
        }
        let error = format!(
            "search bridge already initialized for {}; refusing to reinitialize for {}",
            existing.index_dir().display(),
            index_dir.display()
        );
        drop(guard);
        record_warmup_failure(WarmResource::LexicalIndex, &error);
        return Err(error);
    }
    *guard = Some(Arc::new(bridge));
    drop(guard);
    record_warmup(WarmResource::LexicalIndex, warmup_timer.elapsed());
    Ok(())
}

/// Initialize the global Tantivy bridge, replacing an existing bridge when the
/// requested index directory differs.
pub fn init_or_switch_bridge(index_dir: &Path) -> Result<(), String> {
    use crate::search_cache::WarmResource;
    use crate::search_service::{record_warmup, record_warmup_failure, record_warmup_start};

    record_warmup_start(WarmResource::LexicalIndex);
    let warmup_timer = std::time::Instant::now();
    if let Some(existing) = get_bridge()
        && same_index_dir(existing.index_dir(), index_dir)
    {
        record_warmup(WarmResource::LexicalIndex, warmup_timer.elapsed());
        return Ok(());
    }

    let bridge = match TantivyBridge::open(index_dir) {
        Ok(b) => b,
        Err(e) => {
            record_warmup_failure(WarmResource::LexicalIndex, &e);
            return Err(e);
        }
    };

    let slot = bridge_slot();
    let mut guard = slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = guard.as_ref()
        && same_index_dir(existing.index_dir(), index_dir)
    {
        drop(guard);
        record_warmup(WarmResource::LexicalIndex, warmup_timer.elapsed());
        return Ok(());
    }
    *guard = Some(Arc::new(bridge));
    drop(guard);
    record_warmup(WarmResource::LexicalIndex, warmup_timer.elapsed());
    Ok(())
}

#[must_use]
pub fn is_bridge_initialized_for(index_dir: &Path) -> bool {
    get_bridge()
        .as_ref()
        .is_some_and(|bridge| same_index_dir(bridge.index_dir(), index_dir))
}

/// Get the global Tantivy bridge, if initialized.
pub fn get_bridge() -> Option<Arc<TantivyBridge>> {
    bridge_slot()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Readiness callbacks must not queue behind a bridge replacement.
pub(crate) fn try_get_bridge() -> Option<Arc<TantivyBridge>> {
    bridge_slot().try_read().ok().and_then(|slot| slot.clone())
}

#[cfg(test)]
pub(crate) fn reset_bridge_for_tests() {
    *bridge_slot()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

// ── Incremental indexing ──────────────────────────────────────────────────

/// Metadata required to index a single message into Tantivy.
///
/// This struct carries only the fields needed for the search index — no
/// database connection or query context is required.
#[derive(Debug, Clone)]
pub struct IndexableMessage {
    pub id: i64,
    pub project_id: i64,
    pub project_slug: String,
    pub sender_name: String,
    pub subject: String,
    pub body_md: String,
    pub thread_id: Option<String>,
    pub importance: String,
    pub created_ts: i64,
}

fn add_indexable_message(
    writer: &tantivy::IndexWriter,
    handles: &FieldHandles,
    msg: &IndexableMessage,
) -> Result<(), String> {
    let id_u64 = u64::try_from(msg.id)
        .map_err(|_| format!("message id must be non-negative: {}", msg.id))?;
    let project_id_u64 = u64::try_from(msg.project_id)
        .map_err(|_| format!("project id must be non-negative: {}", msg.project_id))?;

    let mut document = tantivy::doc!(
        handles.id => id_u64,
        handles.doc_kind => "message",
        handles.subject => msg.subject.as_str(),
        handles.body => msg.body_md.as_str(),
        handles.sender => msg.sender_name.as_str(),
        handles.project_slug => msg.project_slug.as_str(),
        handles.project_id => project_id_u64,
        handles.importance => msg.importance.as_str(),
        handles.created_ts => msg.created_ts
    );
    if let Some(thread_id) = msg.thread_id.as_deref() {
        document.add_text(handles.thread_id, thread_id);
    }
    writer
        .add_document(document)
        .map_err(|e| format!("Tantivy add_document error: {e}"))?;

    Ok(())
}

fn upsert_indexable_message(
    writer: &tantivy::IndexWriter,
    handles: &FieldHandles,
    msg: &IndexableMessage,
) -> Result<(), String> {
    let id_u64 = u64::try_from(msg.id)
        .map_err(|_| format!("message id must be non-negative: {}", msg.id))?;
    writer.delete_term(Term::from_field_u64(handles.id, id_u64));
    add_indexable_message(writer, handles, msg)
}

fn refresh_index_health_metrics(bridge: &TantivyBridge) {
    if !bridge.publish_source_state {
        return;
    }
    static LAST_MEASURED: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

    let doc_count =
        manual_index_reader(bridge.index()).map_or(0, |reader| reader.searcher().num_docs());

    // Only perform the expensive recursive filesystem scan occasionally
    // to avoid blocking the synchronous message send path.
    let now = current_unix_micros();
    let last = LAST_MEASURED.load(std::sync::atomic::Ordering::Relaxed);

    // Measure at most once every 60 seconds
    let index_size_bytes = if now - last > 60_000_000 {
        let size = measure_index_dir_bytes(bridge.index_dir());
        LAST_MEASURED.store(now, std::sync::atomic::Ordering::Relaxed);
        size
    } else {
        // Fallback to the last known recorded metric value
        mcp_agent_mail_core::metrics::global_metrics()
            .search
            .tantivy_index_size_bytes
            .load()
    };

    mcp_agent_mail_core::metrics::global_metrics()
        .search
        .update_index_health(index_size_bytes, doc_count);
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct MessageStats {
    count: u64,
    max_id: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct MessageWatermark {
    sequence: u64,
    max_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LexicalChangeClock {
    revision: i64,
    rewrite_revision: i64,
}

#[cfg(feature = "hybrid")]
impl LexicalChangeClock {
    /// A tail scan is safe only while the source has no rewrites or clock reset.
    pub(crate) const fn allows_append_from(self, previous: Self) -> bool {
        self.revision >= previous.revision && self.rewrite_revision == previous.rewrite_revision
    }

    pub(crate) fn insertions_since(self, previous: Self) -> Option<u64> {
        self.allows_append_from(previous)
            .then(|| u64::try_from(self.revision - previous.revision).ok())
            .flatten()
    }
}

#[derive(Clone)]
struct ObservedLexicalSource {
    path: String,
    generation: Option<String>,
    clock: Option<LexicalChangeClock>,
    memory: bool,
    // Probe this in the readiness worker, never in the HTTP callback. A
    // restored file can reuse a logical generation and every clock value.
    file_fingerprint: Option<BackfillDbFingerprint>,
}

impl ObservedLexicalSource {
    fn same_generation_as(&self, other: &Self) -> bool {
        self.path == other.path
            && self.generation == other.generation
            && self.memory == other.memory
            && match (self.file_fingerprint, other.file_fingerprint) {
                (Some(left), Some(right)) => same_backfill_source_file(left, right),
                (None, None) => true,
                _ => false,
            }
    }
}

impl PartialEq for ObservedLexicalSource {
    fn eq(&self, other: &Self) -> bool {
        self.same_generation_as(other) && self.clock == other.clock
    }
}

impl Eq for ObservedLexicalSource {}

fn observe_lexical_source(bridge: &TantivyBridge, source: ObservedLexicalSource) {
    if !bridge.publish_source_state {
        return;
    }
    let mut observed = bridge
        .observed_source
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if observed.as_ref() != Some(&source) {
        *observed = Some(source);
        drop(observed);
        crate::search_service::invalidate_search_cache(
            crate::search_cache::InvalidationTrigger::IndexUpdate,
        );
    }
}

fn record_verified_source(bridge: &TantivyBridge, source: ObservedLexicalSource) {
    if bridge.publish_source_state
        && source.clock.is_some()
        && (source.memory || source.file_fingerprint.is_some())
    {
        *bridge
            .available_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(source.clone());
        *bridge
            .verified_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(source);
    }
}

/// Observe one actual serving-pool snapshot. It can revoke a previous proof,
/// but only a successfully sealed backfill can certify a nonempty source.
pub(crate) fn observe_pool_source(
    bridge: &TantivyBridge,
    path: &str,
    generation: Option<&str>,
    revision: i64,
    rewrite_revision: i64,
    memory: bool,
) {
    observe_lexical_source(
        bridge,
        ObservedLexicalSource {
            path: path.to_string(),
            generation: generation.map(str::to_string),
            clock: Some(LexicalChangeClock {
                revision,
                rewrite_revision,
            }),
            memory,
            file_fingerprint: if memory {
                None
            } else {
                sqlite_file_backfill_fingerprint(path)
            },
        },
    );
}

/// The caller has observed an empty *actual* memory pool, not a freshly
/// opened standalone :memory: database. The source identity is pool-specific.
pub(crate) fn verify_empty_memory_source(
    bridge: &TantivyBridge,
    cx: &asupersync::Cx,
    path: &str,
    generation: Option<&str>,
    revision: i64,
    rewrite_revision: i64,
) -> Result<(), String> {
    let _source_guard = backfill_source_lock(bridge, Some(cx))?;
    backfill_checkpoint(Some(cx))?;
    if fetch_index_message_stats(bridge)?.count != 0 {
        return Err("empty memory mailbox has a nonempty lexical index".to_string());
    }
    let source = ObservedLexicalSource {
        path: path.to_string(),
        generation: generation.map(str::to_string),
        clock: Some(LexicalChangeClock {
            revision,
            rewrite_revision,
        }),
        memory: true,
        file_fingerprint: None,
    };
    observe_lexical_source(bridge, source.clone());
    record_verified_source(bridge, source);
    Ok(())
}

/// An absent clock is an old schema, never evidence that the index is fresh.
///
/// Errors reading a present clock must remain errors rather than becoming a
/// zero revision that could authorize a stale marker.
#[cfg(any(test, feature = "hybrid"))]
pub(crate) fn lexical_change_clock(conn: &DbConn) -> Result<Option<LexicalChangeClock>, String> {
    lexical_change_clock_with_cancellation(conn, None)
}

fn lexical_change_clock_with_cancellation(
    conn: &DbConn,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<Option<LexicalChangeClock>, String> {
    let rows = match query_sync_with_lock_retry(
        conn,
        "lexical change clock",
        "SELECT revision, rewrite_revision FROM lexical_change_clock WHERE id = 1",
        &[],
        cancelled,
    ) {
        Ok(rows) => rows,
        Err(err) if sqlite_error_is_missing_table(&err, "lexical_change_clock") => {
            return Ok(None);
        }
        Err(err) => return Err(format!("cannot read lexical change clock: {err}")),
    };
    let row = rows.first().ok_or("lexical change clock row is missing")?;
    let revision = row
        .get_named::<i64>("revision")
        .map_err(|err| err.to_string())?;
    let rewrite_revision = row
        .get_named::<i64>("rewrite_revision")
        .map_err(|err| err.to_string())?;
    if revision < 0 || rewrite_revision < 0 || rewrite_revision > revision {
        return Err("invalid lexical change clock counters".to_string());
    }
    Ok(Some(LexicalChangeClock {
        revision,
        rewrite_revision,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackfillPlan {
    Skip,
    Incremental { start_after_id: i64 },
    FullRebuild,
}

const BACKFILL_STATE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct BackfillDbFingerprint {
    len_bytes: u64,
    modified_micros: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inode: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct IndexMetaFingerprint {
    len_bytes: u64,
    modified_micros: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BackfillState {
    schema_version: u32,
    /// The canonical live mailbox path the index was built from. Private
    /// snapshot indexes never write this marker.
    db_path: String,
    /// Stat-level fingerprint of the file at `db_path` when the marker was
    /// written. Replacement invalidates the content proof even when a copied
    /// database preserves its logical generation and transaction counters.
    db_fingerprint: BackfillDbFingerprint,
    /// `db_identity.generation_id` of the database the index was built from:
    /// the stable identity that survives same-path file replacement and
    /// changes exactly when the database is re-created (GH#295, GH#296).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    db_generation: Option<String>,
    db_stats: MessageStats,
    #[serde(default)]
    message_watermark: MessageWatermark,
    #[serde(default)]
    change_clock: Option<LexicalChangeClock>,
    #[serde(default)]
    index_meta_fingerprint: Option<IndexMetaFingerprint>,
    index_stats: MessageStats,
    updated_at_micros: i64,
}

fn backfill_state_path(bridge: &TantivyBridge) -> PathBuf {
    bridge.index_dir().join("backfill_state.json")
}

fn current_unix_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|dur| i64::try_from(dur.as_micros()).ok())
        .unwrap_or(0)
}

fn sqlite_file_backfill_fingerprint(db_path: &str) -> Option<BackfillDbFingerprint> {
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
    Some(BackfillDbFingerprint {
        len_bytes: metadata.len(),
        modified_micros,
        device_id,
        inode,
    })
}

fn index_meta_fingerprint(bridge: &TantivyBridge) -> Option<IndexMetaFingerprint> {
    if !bridge.publish_source_state {
        return None;
    }
    let metadata = std::fs::metadata(bridge.index_dir().join("meta.json")).ok()?;
    let modified_micros = metadata
        .modified()
        .ok()
        .and_then(|ts| ts.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|dur| i64::try_from(dur.as_micros()).ok())
        .unwrap_or(0);
    Some(IndexMetaFingerprint {
        len_bytes: metadata.len(),
        modified_micros,
    })
}

/// Device/inode identify a live file across ordinary writes and checkpoints.
/// Without those identifiers, conservatively require the entire stat hint to
/// agree. Matching transaction counters in two restored copies do not prove
/// matching contents: each copy can independently consume the same revisions.
fn same_backfill_source_file(a: BackfillDbFingerprint, b: BackfillDbFingerprint) -> bool {
    match (a.device_id, a.inode, b.device_id, b.inode) {
        (Some(a_device), Some(a_inode), Some(b_device), Some(b_inode)) => {
            a_device == b_device && a_inode == b_inode
        }
        _ => a == b,
    }
}

fn read_backfill_state(bridge: &TantivyBridge) -> Option<BackfillState> {
    if !bridge.publish_source_state {
        return None;
    }
    let path = backfill_state_path(bridge);
    let raw = std::fs::read_to_string(path).ok()?;
    let state = serde_json::from_str::<BackfillState>(&raw).ok()?;
    (state.schema_version == BACKFILL_STATE_SCHEMA_VERSION).then_some(state)
}

#[allow(clippy::too_many_arguments)]
fn write_backfill_state(
    bridge: &TantivyBridge,
    db_path: &str,
    fingerprint: BackfillDbFingerprint,
    db_generation: Option<&str>,
    db_stats: MessageStats,
    message_watermark: MessageWatermark,
    change_clock: Option<LexicalChangeClock>,
    index_meta_fingerprint: Option<IndexMetaFingerprint>,
    index_stats: MessageStats,
) {
    if !bridge.publish_source_state {
        return;
    }
    let path = backfill_state_path(bridge);
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let state = BackfillState {
        schema_version: BACKFILL_STATE_SCHEMA_VERSION,
        db_path: db_path.to_string(),
        db_fingerprint: fingerprint,
        db_generation: db_generation.map(str::to_string),
        db_stats,
        message_watermark,
        change_clock,
        index_meta_fingerprint,
        index_stats,
        updated_at_micros: current_unix_micros(),
    };
    let Ok(payload) = serde_json::to_string_pretty(&state) else {
        return;
    };
    use std::io::Write as _;
    if let Ok(mut pending) = tempfile::NamedTempFile::new_in(parent)
        && pending.write_all(payload.as_bytes()).is_ok()
        && pending.as_file().sync_all().is_ok()
    {
        let _ = pending.persist(path);
    }
}

fn fetch_db_message_stats(
    conn: &DbConn,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<MessageStats, String> {
    // Keep COUNT and MAX in separate scalar subqueries; FrankensQLite rejects
    // mixed aggregate/non-aggregate projections in one SELECT.
    // Also avoid wrapping MAX() with COALESCE() because FrankensQLite's current
    // aggregate planner can classify that shape as mixed aggregate/non-aggregate.
    let rows = match query_sync_with_lock_retry(
        conn,
        "backfill message stats",
        "SELECT \
             (SELECT COUNT(*) FROM messages) AS count, \
             (SELECT MAX(id) FROM messages) AS max_id",
        &[],
        cancelled,
    ) {
        Ok(rows) => rows,
        Err(e) if sqlite_error_is_missing_table(&e, "messages") => {
            return Ok(MessageStats::default());
        }
        Err(e) => return Err(format!("backfill stats query failed: {e}")),
    };
    let Some(row) = rows.first() else {
        return Ok(MessageStats::default());
    };

    let count_i64 = row.get_named::<i64>("count").unwrap_or(0).max(0);
    let max_id_i64 = row.get_named::<i64>("max_id").unwrap_or(0).max(0);

    Ok(MessageStats {
        count: u64::try_from(count_i64).unwrap_or(0),
        max_id: u64::try_from(max_id_i64).unwrap_or(0),
    })
}

fn fetch_db_message_watermark(
    conn: &DbConn,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<MessageWatermark, String> {
    let max_id_rows = match query_sync_with_lock_retry(
        conn,
        "backfill watermark max-id",
        "SELECT MAX(id) AS max_id FROM messages",
        &[],
        cancelled,
    ) {
        Ok(rows) => rows,
        Err(e) if sqlite_error_is_missing_table(&e, "messages") => {
            return Ok(MessageWatermark::default());
        }
        Err(e) => return Err(format!("backfill watermark max-id query failed: {e}")),
    };
    let max_id = max_id_rows
        .first()
        .and_then(|row| row.get_named::<i64>("max_id").ok())
        .and_then(|v| u64::try_from(v.max(0)).ok())
        .unwrap_or(0);

    let sequence = query_sync_with_lock_retry(
        conn,
        "backfill watermark sequence",
        "SELECT seq FROM sqlite_sequence WHERE name = 'messages' LIMIT 1",
        &[],
        cancelled,
    )
    .ok()
    .and_then(|rows| {
        rows.first()
            .and_then(|row| row.get_named::<i64>("seq").ok())
    })
    .and_then(|v| u64::try_from(v.max(0)).ok())
    // Fallback for legacy/malformed sqlite_sequence: max_id still gives a
    // monotonic watermark for append-only message IDs.
    .unwrap_or(max_id);

    backfill_checkpoint(cancelled)?;
    Ok(MessageWatermark { sequence, max_id })
}

fn sqlite_error_is_missing_table(message: &str, table: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let table = table.to_ascii_lowercase();
    lower.contains(&format!("no such table: {table}"))
        || lower.contains(&format!("no such table: main.{table}"))
}

/// Retry budget for search-bridge bootstrap SQLite operations (br-5u3w5).
///
/// Deliberately larger than the pool's hot-path schedule
/// (`SQLITE_LOCK_MAX_RETRIES` = 3, ~175ms total): the bootstrap is a
/// startup/background path where bounded waiting is vastly cheaper than
/// hard-failing the whole lexical bridge. Under sustained slow-fsync writer
/// pressure (the L3 mixed-load reproducer) the engine returns a FAIL-FAST
/// "database is busy" verdict that `busy_timeout` does not absorb, and the
/// contended window lasts as long as the in-process write burst — observed
/// at multiple seconds. The full schedule (~13s) is sized to outlast such a
/// burst; it is only ever consumed while the mailbox is saturated during
/// first-search bootstrap.
const BOOTSTRAP_LOCK_MAX_RETRIES: usize = 12;
const BACKFILL_SOURCE_CHANGED: &str =
    "backfill source changed during scan; index was not published";
const BACKFILL_CANCELLED: &str = "startup lexical backfill cancelled";

/// A foreground request and a startup worker share cancellation checkpoints,
/// but retain their own lifetime and budget. No new timeout is invented here.
trait BackfillCancellation {
    fn check(&self) -> Result<(), String>;

    fn remaining_ms(&self) -> Option<u64> {
        None
    }
}

impl BackfillCancellation for AtomicBool {
    fn check(&self) -> Result<(), String> {
        if self.load(Ordering::Acquire) {
            Err(BACKFILL_CANCELLED.into())
        } else {
            Ok(())
        }
    }
}

impl BackfillCancellation for asupersync::Cx {
    fn check(&self) -> Result<(), String> {
        crate::search_service::check_lexical_request(self)
    }

    fn remaining_ms(&self) -> Option<u64> {
        crate::search_service::request_budget_remaining_ms(self)
    }
}

fn backfill_checkpoint(cancelled: Option<&dyn BackfillCancellation>) -> Result<(), String> {
    cancelled.map_or(Ok(()), BackfillCancellation::check)
}

fn backfill_wait(
    delay: std::time::Duration,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<(), String> {
    let started = std::time::Instant::now();
    loop {
        backfill_checkpoint(cancelled)?;
        let remaining = delay.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(if cancelled.is_some() {
            remaining.min(std::time::Duration::from_millis(10))
        } else {
            remaining
        });
    }
}

fn backfill_source_lock<'a>(
    bridge: &'a TantivyBridge,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<MutexGuard<'a, ()>, String> {
    if cancelled.is_none() {
        return Ok(bridge
            .source_operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner));
    }
    loop {
        backfill_checkpoint(cancelled)?;
        match bridge.source_operation.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
            Err(TryLockError::WouldBlock) => {
                #[cfg(test)]
                observe_backfill_lock_wait("source");
                backfill_wait(std::time::Duration::from_millis(10), cancelled)?;
            }
        }
    }
}

/// A rejected scan has already rolled back its unpublished writer changes.
/// Interactive searches may retry that whole scan on a fresh connection;
/// they must never publish the rejected scan or treat it as a successful empty index.
pub(crate) fn with_backfill_source_retry<T>(
    operation: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    with_backfill_source_retry_cancellable(None, operation)
}

pub(crate) fn with_backfill_source_retry_for_request<T>(
    cx: &asupersync::Cx,
    operation: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    with_backfill_source_retry_cancellable(Some(cx), operation)
}

fn with_backfill_source_retry_cancellable<T>(
    cancelled: Option<&dyn BackfillCancellation>,
    mut operation: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let mut retry = 0;
    loop {
        backfill_checkpoint(cancelled)?;
        match operation() {
            Err(error)
                if error == BACKFILL_SOURCE_CHANGED && retry < BOOTSTRAP_LOCK_MAX_RETRIES =>
            {
                tracing::warn!(
                    retry = retry + 1,
                    "search source changed; restarting the rejected backfill"
                );
                backfill_wait(bootstrap_lock_retry_delay(retry), cancelled)?;
                retry += 1;
            }
            result => return result,
        }
    }
}

/// Exponential backoff for [`with_bootstrap_lock_retry`]:
/// 25/50/100/200/400/800/1600ms then capped at 2s — ≈13s total across all
/// [`BOOTSTRAP_LOCK_MAX_RETRIES`] retries.
fn bootstrap_lock_retry_delay(retry_index: usize) -> std::time::Duration {
    let exponent = u32::try_from(retry_index.min(6)).unwrap_or(6);
    std::time::Duration::from_millis(25_u64.saturating_mul(1_u64 << exponent))
        .min(std::time::Duration::from_secs(2))
}

/// Run a search-bridge bootstrap/backfill SQLite operation with bounded
/// lock/busy retry (br-5u3w5).
///
/// The bootstrap opens its own bespoke connection while live workers hammer
/// the same WAL mailbox; on slow-fsync storage both the open and its reads
/// can surface `SQLITE_BUSY` ("database is busy"), and without retry the
/// whole lexical-bridge bootstrap failed hard (~1-in-5 runs of the L3
/// mixed-load reproducer). Errors that are not lock/busy-classified
/// (including missing-table probes) are returned unchanged so caller-side
/// classification keeps working.
fn with_bootstrap_lock_retry<T, E: std::fmt::Display>(
    operation: &str,
    cancelled: Option<&dyn BackfillCancellation>,
    mut op: impl FnMut() -> Result<T, E>,
) -> Result<T, String> {
    let mut retries = 0_usize;
    loop {
        backfill_checkpoint(cancelled)?;
        match op() {
            Ok(value) => {
                backfill_checkpoint(cancelled)?;
                return Ok(value);
            }
            Err(err) => {
                let message = err.to_string();
                if !crate::error::is_lock_error(&message) || retries >= BOOTSTRAP_LOCK_MAX_RETRIES {
                    return Err(message);
                }
                let delay = bootstrap_lock_retry_delay(retries);
                tracing::warn!(
                    operation,
                    error = %message,
                    retry = retries + 1,
                    max_retries = BOOTSTRAP_LOCK_MAX_RETRIES,
                    delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    "search backfill operation hit lock/busy error; retrying"
                );
                backfill_wait(delay, cancelled)?;
                retries += 1;
            }
        }
    }
}

fn query_sync_with_lock_retry(
    conn: &DbConn,
    operation: &str,
    sql: &str,
    params: &[Value],
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<Vec<sqlmodel_core::Row>, String> {
    with_bootstrap_lock_retry(operation, cancelled, || conn.query_sync(sql, params))
}

/// Open the bespoke backfill connection with bounded lock retry, and give it
/// the engine-level busy waiting the rest of the db layer applies to its
/// FrankenSQLite connections (br-5u3w5). Without a `busy_timeout` this
/// connection surfaced writer contention as an immediate "database is busy"
/// hard failure.
fn open_backfill_conn(db_path: &str) -> Result<crate::DbConnGuard, String> {
    open_backfill_conn_with_cancellation(db_path, None)
}

fn open_backfill_conn_with_cancellation(
    db_path: &str,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<crate::DbConnGuard, String> {
    backfill_checkpoint(cancelled)?;
    if db_path != ":memory:" {
        let metadata = std::fs::metadata(db_path)
            .map_err(|error| format!("backfill: cannot open DB {db_path}: {error}"))?;
        if !metadata.is_file() {
            return Err(format!(
                "backfill: cannot open DB {db_path}: not a regular file"
            ));
        }
    }
    let conn = crate::guard_db_conn(
        with_bootstrap_lock_retry("backfill open", cancelled, || DbConn::open_file(db_path))
            .map_err(|e| format!("backfill: cannot open DB {db_path}: {e}"))?,
        "search backfill connection",
    );
    // A retry inherits the caller's remaining budget. A native call already
    // in progress still owns its worker until it returns.
    let busy_timeout_ms = cancelled
        .and_then(BackfillCancellation::remaining_ms)
        .unwrap_or(10_000)
        .min(10_000);
    with_bootstrap_lock_retry("backfill busy_timeout pragma", cancelled, || {
        conn.execute_raw(&format!("PRAGMA busy_timeout = {busy_timeout_ms};"))
    })
    .map_err(|e| format!("backfill: busy_timeout pragma failed: {e}"))?;
    Ok(conn)
}

fn open_read_only_backfill_conn(db_path: &str) -> Result<crate::DbConnGuard, String> {
    crate::pool::open_guarded_read_only_franken_existing_file(
        Path::new(db_path),
        "live lexical refresh",
    )
    .map(|conn| crate::guard_db_conn(conn, "read-only search backfill connection"))
    .map_err(|error| error.to_string())
}

/// Old schemas lack transactional change counters. Keep their scan in one
/// read transaction and compare its indexed contents with a fresh transaction
/// before publishing. The extra passes are limited to those old schemas and
/// retain at most one page plus one serialized row at a time.
fn legacy_backfill_content_digest(
    conn: &DbConn,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<[u8; 32], String> {
    let mut digest = Sha256::new();
    for sql in [
        "SELECT id, name FROM agents WHERE (? IS NULL OR id > ?) ORDER BY id LIMIT 500",
        "SELECT id, slug FROM projects WHERE (? IS NULL OR id > ?) ORDER BY id LIMIT 500",
        "SELECT id, project_id, sender_id, subject, body_md, thread_id, importance, created_ts \
         FROM messages WHERE (? IS NULL OR id > ?) ORDER BY id LIMIT 500",
    ] {
        digest.update(sql.as_bytes());
        let mut last_id = Value::Null;
        loop {
            backfill_checkpoint(cancelled)?;
            let rows = query_sync_with_lock_retry(
                conn,
                "legacy backfill content seal",
                sql,
                &[last_id.clone(), last_id.clone()],
                cancelled,
            )
            .map_err(|error| format!("legacy backfill content query failed: {error}"))?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                let id = row
                    .get_as::<i64>(0)
                    .map_err(|error| format!("legacy backfill row id: {error}"))?;
                let encoded = serde_json::to_vec(&row.values().collect::<Vec<_>>())
                    .map_err(|error| format!("legacy backfill row encoding: {error}"))?;
                let length = u64::try_from(encoded.len())
                    .map_err(|error| format!("legacy backfill row length: {error}"))?;
                digest.update(length.to_le_bytes());
                digest.update(encoded);
                last_id = Value::BigInt(id);
            }
        }
    }
    Ok(digest.finalize().into())
}

fn backfill_table_exists(
    conn: &DbConn,
    table: &str,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<bool, String> {
    match query_sync_with_lock_retry(
        conn,
        "backfill table probe",
        &format!("SELECT 1 FROM {table} LIMIT 1"),
        &[],
        cancelled,
    ) {
        Ok(_) => Ok(true),
        Err(e) if sqlite_error_is_missing_table(&e, table) => Ok(false),
        Err(e) => Err(format!("backfill table probe failed for {table}: {e}")),
    }
}

fn fetch_id_text_map(
    conn: &DbConn,
    sql: &str,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<HashMap<i64, String>, String> {
    let rows = query_sync_with_lock_retry(conn, "backfill id/text map", sql, &[], cancelled)
        .map_err(|e| format!("backfill map query failed: {e}"))?;
    let mut out = HashMap::with_capacity(rows.len());
    for row in rows {
        let id = row.get_named::<i64>("id").unwrap_or(0);
        let value = row.get_named::<String>("value").unwrap_or_default();
        out.insert(id, value);
    }
    Ok(out)
}

fn fetch_db_tail_count(
    conn: &DbConn,
    start_after_id: i64,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<u64, String> {
    let rows = query_sync_with_lock_retry(
        conn,
        "backfill tail count",
        "SELECT COUNT(*) AS count FROM messages WHERE id > ?",
        &[Value::BigInt(start_after_id)],
        cancelled,
    )
    .map_err(|e| format!("backfill tail-count query failed: {e}"))?;
    let count_i64 = rows
        .first()
        .and_then(|row| row.get_named::<i64>("count").ok())
        .unwrap_or(0)
        .max(0);
    Ok(u64::try_from(count_i64).unwrap_or(0))
}

/// Whether every source change since a scan began was a new message the scan
/// was never meant to cover (br-kp1in.18): the rewrite counter is unchanged,
/// each revision added exactly one row, and the scanned id range
/// `(after, max]` still holds exactly the rows the scan indexed. Message ids
/// are allocated before commit, so a late commit inside the range is possible
/// and is caught by the range count. Read in one snapshot; any doubt answers
/// `false`, which keeps the strict source-changed refusal.
fn only_appends_outside_scanned_range(
    seal: &DbConn,
    start: Option<LexicalChangeClock>,
    rows_at_start: u64,
    (after, max): (i64, i64),
    indexed_in_range: usize,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<bool, String> {
    let Some(start) = start else {
        return Ok(false);
    };
    seal.execute_sync("BEGIN DEFERRED", &[])
        .map_err(|error| format!("backfill seal snapshot: {error}"))?;
    let verdict = (|| {
        let Some(now) = lexical_change_clock_with_cancellation(seal, cancelled)? else {
            return Ok(false);
        };
        if now.rewrite_revision != start.rewrite_revision || now.revision < start.revision {
            return Ok(false);
        }
        let rows_now = fetch_db_message_stats(seal, cancelled)?.count;
        let revision_delta = u64::try_from(now.revision - start.revision).unwrap_or(u64::MAX);
        if rows_now.checked_sub(rows_at_start) != Some(revision_delta) {
            return Ok(false);
        }
        let rows_in_range = query_sync_with_lock_retry(
            seal,
            "backfill seal range count",
            "SELECT COUNT(*) AS count FROM messages WHERE id > ? AND id <= ?",
            &[Value::BigInt(after), Value::BigInt(max)],
            cancelled,
        )
        .map_err(|error| format!("backfill seal range count failed: {error}"))?
        .first()
        .and_then(|row| row.get_named::<i64>("count").ok())
        .and_then(|count| usize::try_from(count).ok());
        Ok(rows_in_range == Some(indexed_in_range))
    })();
    let _ = seal.execute_sync("COMMIT", &[]);
    verdict
}

/// An incremental plan resuming after a still-valid marker, if the marker
/// recorded a complete index and the rows it covered are all still present.
/// Callers must already have proven the source append-only since the marker.
fn marker_resume_plan(
    conn: &DbConn,
    bridge: &TantivyBridge,
    db: MessageStats,
    state: Option<&BackfillState>,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<Option<BackfillPlan>, String> {
    let Some(state) = state else {
        return Ok(None);
    };
    if state.db_stats.count == 0 || state.index_stats != state.db_stats {
        return Ok(None);
    }
    let Ok(marker_max_id) = i64::try_from(state.db_stats.max_id) else {
        return Ok(None);
    };
    let rows_through_marker =
        db.count
            .saturating_sub(fetch_db_tail_count(conn, marker_max_id, cancelled)?);
    if rows_through_marker != state.db_stats.count {
        return Ok(None);
    }
    // The marker records earlier coverage, not the survival of that prefix
    // after index damage. A live-indexed tail can mask missing prefix rows
    // in the total count; inspect the committed message prefix itself.
    backfill_checkpoint(cancelled)?;
    let reader = manual_index_reader(bridge.index())
        .map_err(|error| format!("backfill prefix reader error: {error}"))?;
    let query = BooleanQuery::intersection(vec![
        Box::new(TermQuery::new(
            Term::from_field_text(bridge.handles().doc_kind, "message"),
            IndexRecordOption::Basic,
        )),
        Box::new(RangeQuery::new(
            Bound::Unbounded,
            Bound::Included(Term::from_field_u64(
                bridge.handles().id,
                state.db_stats.max_id,
            )),
        )),
    ]);
    let indexed_prefix = reader
        .searcher()
        .search(&query, &Count)
        .map_err(|error| format!("backfill prefix count failed: {error}"))?;
    backfill_checkpoint(cancelled)?;
    if u64::try_from(indexed_prefix).ok() != Some(state.index_stats.count) {
        // Known index loss invalidates availability even when the fallback
        // chooses incremental repair. Revoke before it waits for the writer.
        bridge.revoke_source_proof();
        return Ok(None);
    }
    Ok(Some(BackfillPlan::Incremental {
        start_after_id: marker_max_id,
    }))
}

/// Id windows below the index maximum searched for missing messages, nearest
/// first (see [`recent_hole_repair_plan`]).
const RECENT_HOLE_WINDOWS: [i64; 2] = [64, 4096];

/// An incremental plan that re-ingests from just below the lowest message the
/// index lacks, when every missing message sits a little below the index
/// maximum. Deliveries allocate ids before they commit, so a catch-up can index
/// id N while N-1 is still in flight; N-1 then commits below the index maximum
/// and reads as a hole, which used to cost a full rebuild under the source
/// lock on every such race. Callers must already have proven the source
/// append-only since the marker; upserts make re-ingested overlap harmless.
fn recent_hole_repair_plan(
    conn: &DbConn,
    bridge: &TantivyBridge,
    db: MessageStats,
    index: MessageStats,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<Option<BackfillPlan>, String> {
    // Only the append shape: an index holding an id the source lacks needs
    // the rebuild's delete_all_documents.
    let Ok(index_max_id) = i64::try_from(index.max_id) else {
        return Ok(None);
    };
    if db.max_id < index.max_id {
        return Ok(None);
    }
    let tail = fetch_db_tail_count(conn, index_max_id, cancelled)?;
    let Some(holes) = db
        .count
        .checked_sub(index.count.saturating_add(tail))
        .filter(|holes| *holes > 0)
    else {
        return Ok(None);
    };
    let reader = manual_index_reader(bridge.index())
        .map_err(|e| format!("backfill index reader error: {e}"))?;
    let searcher = reader.searcher();
    let id_field = bridge.handles().id;
    for window in RECENT_HOLE_WINDOWS {
        let rows = query_sync_with_lock_retry(
            conn,
            "backfill hole scan",
            "SELECT id FROM messages WHERE id > ? AND id <= ? ORDER BY id",
            &[
                Value::BigInt(index_max_id.saturating_sub(window)),
                Value::BigInt(index_max_id),
            ],
            cancelled,
        )
        .map_err(|e| format!("backfill hole scan failed: {e}"))?;
        let mut missing = Vec::new();
        for id in rows
            .iter()
            .filter_map(|row| row.get_named::<i64>("id").ok())
        {
            backfill_checkpoint(cancelled)?;
            let Ok(id_u64) = u64::try_from(id) else {
                return Ok(None);
            };
            let indexed = searcher
                .search(
                    &TermQuery::new(
                        Term::from_field_u64(id_field, id_u64),
                        IndexRecordOption::Basic,
                    ),
                    &Count,
                )
                .map_err(|e| format!("backfill hole lookup failed: {e}"))?;
            if indexed == 0 {
                missing.push(id);
            }
        }
        if u64::try_from(missing.len()).is_ok_and(|found| found == holes) {
            return Ok(missing.first().map(|lowest| BackfillPlan::Incremental {
                start_after_id: lowest.saturating_sub(1),
            }));
        }
    }
    Ok(None)
}

fn fetch_index_message_stats(bridge: &TantivyBridge) -> Result<MessageStats, String> {
    let reader = manual_index_reader(bridge.index())
        .map_err(|e| format!("backfill index reader error: {e}"))?;
    let searcher = reader.searcher();
    let handles = bridge.handles();
    let message_query = TermQuery::new(
        Term::from_field_text(handles.doc_kind, "message"),
        IndexRecordOption::Basic,
    );
    let count = searcher
        .search(&message_query, &Count)
        .map_err(|e| format!("backfill index count query failed: {e}"))?;
    if count == 0 {
        return Ok(MessageStats {
            count: 0,
            max_id: 0,
        });
    }
    let top_docs: Vec<(Option<u64>, tantivy::DocAddress)> = searcher
        .search(
            &message_query,
            &TopDocs::with_limit(1).order_by_fast_field::<u64>("id", Order::Desc),
        )
        .map_err(|e| format!("backfill index max-id query failed: {e}"))?;
    let max_id = top_docs.first().and_then(|(id, _)| *id).unwrap_or(0);

    Ok(MessageStats {
        count: u64::try_from(count).unwrap_or(u64::MAX),
        max_id,
    })
}

fn choose_backfill_plan(
    conn: &DbConn,
    db: MessageStats,
    index: MessageStats,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<BackfillPlan, String> {
    if db.count == 0 {
        return Ok(if index.count == 0 {
            BackfillPlan::Skip
        } else {
            // DB was cleared/reset — clear stale index docs too.
            BackfillPlan::FullRebuild
        });
    }

    if index.count == 0 {
        return Ok(BackfillPlan::FullRebuild);
    }

    if db.count == index.count && db.max_id == index.max_id {
        return Ok(BackfillPlan::Skip);
    }

    if db.max_id >= index.max_id && db.count >= index.count {
        let Ok(start_after_id) = i64::try_from(index.max_id) else {
            return Ok(BackfillPlan::FullRebuild);
        };
        let tail_count = fetch_db_tail_count(conn, start_after_id, cancelled)?;
        if index.count.saturating_add(tail_count) == db.count {
            // Pure append since the last indexed id.
            return Ok(BackfillPlan::Incremental { start_after_id });
        }
    }

    // Any other shape implies deletes/resets/mismatch; rebuild is the safe path.
    Ok(BackfillPlan::FullRebuild)
}

/// One indexing worker keeps merge threads bounded on the retained writer;
/// mailbox write rates never need parallel segment building.
const TANTIVY_WRITER_THREADS: usize = 1;
const TANTIVY_WRITER_MEMORY_BUDGET_BYTES: usize = 15_000_000;

#[cfg(test)]
type BackfillScanObserver = Box<dyn FnMut(usize)>;

#[cfg(test)]
type BackfillLockWaitObserver = Box<dyn FnOnce(&'static str)>;

#[cfg(test)]
std::thread_local! {
    // Coordinate a real second connection's commit after a paged scan has
    // passed the former intermediate-publication boundary.
    static BACKFILL_SCAN_OBSERVER: std::cell::RefCell<Option<BackfillScanObserver>> =
        std::cell::RefCell::new(None);
    // Observe real mutex contention before a test requests cancellation.
    static BACKFILL_LOCK_WAIT_OBSERVER: std::cell::RefCell<Option<BackfillLockWaitObserver>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn observe_backfill_lock_wait(lock: &'static str) {
    if let Some(observer) =
        BACKFILL_LOCK_WAIT_OBSERVER.with(|observer| observer.borrow_mut().take())
    {
        observer(lock);
    }
}

/// Acquire an IndexWriter with retries. Tantivy acquires an exclusive directory lock
/// for writers. In concurrent environments, this can fail. We retry a few times
/// with exponential backoff to handle writers from older binaries or external tools.
/// Prefix of the error returned when another process holds the index writer:
/// normally the running server, which keeps the live index current itself.
pub(crate) const WRITER_HELD_ELSEWHERE: &str = "Tantivy index writer is held by another process";

/// Whether a lexical refresh failed only because another process owns the
/// index writer (br-kp1in.18). The index stays available in that case.
#[must_use]
pub fn is_writer_held_elsewhere(error: &str) -> bool {
    error.contains(WRITER_HELD_ELSEWHERE)
}

/// What to do when another process holds the index writer lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterBusyPolicy {
    /// Back off and retry: the holder is usually a short-lived peer.
    Retry,
    /// Report [`WRITER_HELD_ELSEWHERE`] at once. For the CLI's best-effort
    /// live refresh the holder is normally the running server, which keeps
    /// the writer for its whole lifetime, so retrying only added 1.55 s of
    /// sleep to every `am robot search` (br-kp1in.18).
    FailFast,
}

fn acquire_writer_with_retry(
    index: &tantivy::Index,
    busy: WriterBusyPolicy,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<tantivy::IndexWriter, String> {
    let mut retries = 5;
    let mut delay = std::time::Duration::from_millis(50);
    loop {
        backfill_checkpoint(cancelled)?;
        match index
            .writer_with_num_threads(TANTIVY_WRITER_THREADS, TANTIVY_WRITER_MEMORY_BUDGET_BYTES)
        {
            Ok(writer) => return Ok(writer),
            Err(e) => {
                let lock_busy = matches!(
                    e,
                    tantivy::TantivyError::LockFailure(
                        tantivy::directory::error::LockError::LockBusy,
                        _
                    )
                );
                if lock_busy && (retries == 0 || busy == WriterBusyPolicy::FailFast) {
                    return Err(format!("{WRITER_HELD_ELSEWHERE}: {e}"));
                }
                if retries == 0 {
                    return Err(format!("Tantivy writer error (after retries): {e}"));
                }
                retries -= 1;
                backfill_wait(delay, cancelled)?;
                delay *= 2; // Exponential backoff
            }
        }
    }
}

fn with_tantivy_writer_policy<T>(
    bridge: &TantivyBridge,
    busy: WriterBusyPolicy,
    cancelled: Option<&dyn BackfillCancellation>,
    operation: impl FnOnce(&mut tantivy::IndexWriter) -> Result<T, String>,
) -> Result<T, String> {
    let mut slot = match if cancelled.is_some() {
        loop {
            backfill_checkpoint(cancelled)?;
            match bridge.writer.try_lock() {
                Ok(guard) => break Ok(guard),
                Err(TryLockError::Poisoned(error)) => break Err(error),
                Err(TryLockError::WouldBlock) => {
                    #[cfg(test)]
                    observe_backfill_lock_wait("writer");
                    backfill_wait(std::time::Duration::from_millis(10), cancelled)?;
                }
            }
        }
    } else {
        bridge.writer.lock()
    } {
        Ok(guard) => guard,
        Err(poisoned) => {
            // A panic mid-write leaves the retained writer in an unknown
            // state; drop it so the next call re-acquires a clean one.
            let mut guard = poisoned.into_inner();
            *guard = None;
            guard
        }
    };
    if slot.is_none() {
        *slot = Some(acquire_writer_with_retry(bridge.index(), busy, cancelled)?);
    }
    let writer = slot
        .as_mut()
        .expect("retained Tantivy writer initialized above");
    let result = operation(writer);
    if result.is_err() {
        // The retained writer may hold uncommitted operations from the failed
        // closure; dropping it rolls them back so they cannot ride along with
        // a later caller's commit.
        *slot = None;
    }
    result
}

// Delivery does not write this index (br-kp1in.32): `search_database` catches
// it up from the committed source before every query, and
// `search_service::note_message_ingested` drops cached result sets (GH#227).

// ── Startup backfill ─────────────────────────────────────────────────────

pub(crate) fn resolve_search_sqlite_path_from_database_url(db_url: &str) -> Option<String> {
    let database_url = if Path::new(db_url).is_absolute() {
        std::borrow::Cow::Owned(format!("sqlite:///{db_url}"))
    } else {
        std::borrow::Cow::Borrowed(db_url)
    };
    crate::pool::resolve_mailbox_sqlite_path(&database_url)
        .ok()
        .map(|resolved| resolved.canonical_path)
}

/// Backfill the Tantivy index with all messages from the database.
///
/// Uses a sync `DbConn` (`FrankenSQLite`) to scan messages and their sender and
/// project metadata. Unchanged transaction counters skip the scan; a proven
/// append-only tail is indexed incrementally. Edits, deletes and identity
/// changes rebuild the index with one publication after the scan succeeds.
///
/// Returns `(indexed_count, skipped_count)`. A freshness skip reports the
/// existing message count in `skipped_count`.
pub fn backfill_from_db(db_url: &str) -> Result<(usize, usize), String> {
    backfill_from_db_as(db_url, None)
}

/// Run the ordinary startup backfill while its server still owns the mailbox.
///
/// Cancellation interrupts local lock/retry waits and checks each scan page
/// and publication boundary. An in-flight native operation finishes before
/// returning; callers must still join their worker before releasing authority.
/// Interrupted scans drop their unpublished writer operations and never claim
/// a fresh completion marker, so a subsequent startup can safely retry.
pub fn backfill_from_db_cancellable(
    db_url: &str,
    cancelled: &AtomicBool,
) -> Result<(usize, usize), String> {
    backfill_checkpoint(Some(cancelled))?;
    let Some(bridge) = get_bridge() else {
        return Ok((0, 0));
    };
    let _source_guard = backfill_source_lock(&bridge, Some(cancelled))?;
    backfill_into_bridge_locked_with_opener(
        &bridge,
        db_url,
        None,
        |db_path| open_backfill_conn_with_cancellation(db_path, Some(cancelled)),
        WriterBusyPolicy::Retry,
        Some(cancelled),
    )
}

/// Catch up for one foreground request using its original cancellation and
/// deadline. This does not detach a worker or renew the budget at each retry.
pub(crate) fn backfill_for_request(
    cx: &asupersync::Cx,
    pool: &crate::DbPool,
    db_url: &str,
    identity_path: Option<&str>,
) -> Result<(usize, usize), String> {
    backfill_checkpoint(Some(cx))?;
    let Some(bridge) = get_bridge() else {
        return Ok((0, 0));
    };
    let _source_guard = backfill_source_lock(&bridge, Some(cx))?;
    backfill_into_bridge_locked_with_opener(
        &bridge,
        db_url,
        identity_path,
        |path| {
            pool.verify_sqlite_authority("request lexical backfill")
                .map_err(|error| error.to_string())?;
            open_backfill_conn_with_cancellation(path, Some(cx))
        },
        WriterBusyPolicy::Retry,
        Some(cx),
    )
}

/// Refresh one frozen serving pool for its lifecycle-owned maintenance
/// worker. Every new source connection repeats that pool's authority check.
pub(crate) fn backfill_for_pool_cancellable(
    pool: &crate::DbPool,
    db_url: &str,
    stopped: &AtomicBool,
) -> Result<(usize, usize), String> {
    backfill_checkpoint(Some(stopped))?;
    let bridge = get_bridge().ok_or("lexical bridge is unavailable")?;
    let _source_guard = backfill_source_lock(&bridge, Some(stopped))?;
    with_backfill_source_retry_cancellable(Some(stopped), || {
        pool.verify_sqlite_authority("owned lexical maintenance")
            .map_err(|error| error.to_string())?;
        backfill_into_bridge_locked_with_opener(
            &bridge,
            db_url,
            Some(pool.search_identity_path()),
            |path| {
                pool.verify_sqlite_authority("owned lexical maintenance source")
                    .map_err(|error| error.to_string())?;
                open_backfill_conn_with_cancellation(path, Some(stopped))
            },
            WriterBusyPolicy::Retry,
            Some(stopped),
        )
    })
}

/// Backfill with an explicit mailbox identity.
///
/// Private snapshots must use private snapshot search; they cannot publish
/// into the live index under either their temporary path or the mailbox's
/// canonical identity.
pub fn backfill_from_db_as(
    db_url: &str,
    identity_path: Option<&str>,
) -> Result<(usize, usize), String> {
    let Some(bridge) = get_bridge() else {
        return Ok((0, 0));
    };
    backfill_into_bridge(&bridge, db_url, identity_path)
}

/// Refresh the actual live source without opening it with write permissions.
/// Every scan retry and the publication seal repeat guarded native admission.
pub(crate) fn backfill_read_only_live(db_url: &str, index_dir: &Path) -> Result<(), String> {
    init_or_switch_bridge(index_dir)?;
    let bridge = get_bridge().ok_or("lexical bridge disappeared during live refresh")?;
    if !same_index_dir(bridge.index_dir(), index_dir) {
        return Err("lexical bridge changed during live refresh".to_string());
    }
    let _source_guard = bridge
        .source_operation
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    with_backfill_source_retry(|| {
        backfill_into_bridge_locked_with_opener(
            &bridge,
            db_url,
            None,
            open_read_only_backfill_conn,
            WriterBusyPolicy::FailFast,
            None,
        )
    })?;
    Ok(())
}

/// Search a private database materialization with the same lexical parser,
/// filters and ranking as the live index, without modifying global bridge
/// state, live index bytes or the process-wide result cache.
pub(crate) fn search_private_snapshot(
    cx: Option<&asupersync::Cx>,
    db_url: &str,
    query: &PlannerQuery,
) -> Result<Vec<PlannerResult>, String> {
    let cancelled = cx.map(|cx| cx as &dyn BackfillCancellation);
    backfill_checkpoint(cancelled)?;
    let index = private_snapshot_index(db_url, cancelled)?;
    backfill_checkpoint(cancelled)?;
    let results = index.bridge.search_inner(query, false)?;
    backfill_checkpoint(cancelled)?;
    Ok(results)
}

/// A private lexical index of one snapshot source. Searches of the same
/// unchanged source share it (br-v0cwt): building it reads the whole mailbox,
/// 5.5 s at 203,498 messages, and while a server warms up every search is
/// answered from a private snapshot.
struct PrivateSnapshotIndex {
    /// The source as it was before the build read it, so the index holds
    /// that state or a later one. `None` for a source whose changes cannot be
    /// observed (no change clock, no file identity): never shared.
    source: Option<ObservedLexicalSource>,
    bridge: TantivyBridge,
    // Keep the corpus on disk: a RAM directory retains every segment even
    // after the writer's bounded buffer flushes. The directory goes when the
    // last search using the index drops it; the bridge is dropped first.
    _directory: tempfile::TempDir,
}

/// Indexes kept per process, and how long one may stay unused: enough for a
/// warm-up's searches, not a copy of the mailbox kept for good.
const PRIVATE_SNAPSHOT_INDEX_LIMIT: usize = 4;
const PRIVATE_SNAPSHOT_INDEX_IDLE: std::time::Duration = std::time::Duration::from_secs(60);

struct CachedPrivateSnapshotIndex {
    index: Arc<PrivateSnapshotIndex>,
    last_used: std::time::Instant,
}

static PRIVATE_SNAPSHOT_INDEXES: Mutex<Vec<CachedPrivateSnapshotIndex>> = Mutex::new(Vec::new());
/// One build at a time, so searches that arrive together share one index.
static PRIVATE_SNAPSHOT_BUILD: Mutex<()> = Mutex::new(());

fn private_snapshot_index(
    db_url: &str,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<Arc<PrivateSnapshotIndex>, String> {
    let Some(source) = private_snapshot_source(db_url, cancelled)? else {
        return build_private_snapshot_index(db_url, None, cancelled);
    };
    if let Some(index) = cached_private_snapshot_index(&source) {
        return Ok(index);
    }
    let build = private_snapshot_build_lock(cancelled)?;
    // A search that waited here finds the index the previous holder built.
    if let Some(index) = cached_private_snapshot_index(&source) {
        return Ok(index);
    }
    let index = build_private_snapshot_index(db_url, Some(source), cancelled)?;
    remember_private_snapshot_index(&index);
    drop(build);
    Ok(index)
}

/// The identity the live index uses to prove itself current: path, logical
/// generation, change clock and file identity. A replaced file can keep the
/// first three, so its identity counts too.
fn private_snapshot_source(
    db_url: &str,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<Option<ObservedLexicalSource>, String> {
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(db_url) {
        return Ok(None);
    }
    let Some(db_path) = resolve_search_sqlite_path_from_database_url(db_url) else {
        return Ok(None);
    };
    let conn = open_backfill_conn_with_cancellation(&db_path, cancelled)?;
    let generation = crate::queries::db_generation_id_conn(&conn);
    let Some(clock) = lexical_change_clock_with_cancellation(&conn, cancelled)? else {
        return Ok(None);
    };
    let Some(file_fingerprint) = sqlite_file_backfill_fingerprint(&db_path) else {
        return Ok(None);
    };
    Ok(Some(ObservedLexicalSource {
        path: db_path,
        generation,
        clock: Some(clock),
        memory: false,
        file_fingerprint: Some(file_fingerprint),
    }))
}

fn build_private_snapshot_index(
    db_url: &str,
    source: Option<ObservedLexicalSource>,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<Arc<PrivateSnapshotIndex>, String> {
    #[cfg(test)]
    count_private_snapshot_build(db_url);
    let directory =
        tempfile::tempdir().map_err(|error| format!("private lexical index: {error}"))?;
    let bridge = TantivyBridge::open_scoped(directory.path(), false)?;
    with_backfill_source_retry_cancellable(cancelled, || {
        backfill_into_bridge_locked_with_opener(
            &bridge,
            db_url,
            None,
            |path| open_backfill_conn_with_cancellation(path, cancelled),
            WriterBusyPolicy::Retry,
            cancelled,
        )
    })?;
    Ok(Arc::new(PrivateSnapshotIndex {
        source,
        bridge,
        _directory: directory,
    }))
}

fn cached_private_snapshot_index(
    source: &ObservedLexicalSource,
) -> Option<Arc<PrivateSnapshotIndex>> {
    let mut indexes = PRIVATE_SNAPSHOT_INDEXES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    indexes.retain(|cached| now.duration_since(cached.last_used) < PRIVATE_SNAPSHOT_INDEX_IDLE);
    let index = indexes
        .iter_mut()
        .find(|cached| cached.index.source.as_ref() == Some(source))
        .map(|cached| {
            cached.last_used = now;
            Arc::clone(&cached.index)
        });
    drop(indexes);
    index
}

fn remember_private_snapshot_index(index: &Arc<PrivateSnapshotIndex>) {
    let Some(source) = index.source.as_ref() else {
        return;
    };
    let mut indexes = PRIVATE_SNAPSHOT_INDEXES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // An older state of the same file never answers again.
    indexes.retain(|cached| {
        cached
            .index
            .source
            .as_ref()
            .is_some_and(|cached| cached.path != source.path)
    });
    if indexes.len() >= PRIVATE_SNAPSHOT_INDEX_LIMIT
        && let Some(least_recent) = indexes
            .iter()
            .enumerate()
            .min_by_key(|(_, cached)| cached.last_used)
            .map(|(position, _)| position)
    {
        indexes.remove(least_recent);
    }
    indexes.push(CachedPrivateSnapshotIndex {
        index: Arc::clone(index),
        last_used: std::time::Instant::now(),
    });
}

/// Release private indexes nobody has used for a while. Called when the live
/// index answers, so a warm-up's index does not outlive the warm-up.
fn release_idle_private_snapshot_indexes() {
    let mut indexes = PRIVATE_SNAPSHOT_INDEXES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !indexes.is_empty() {
        let now = std::time::Instant::now();
        indexes.retain(|cached| now.duration_since(cached.last_used) < PRIVATE_SNAPSHOT_INDEX_IDLE);
    }
}

fn private_snapshot_build_lock(
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<MutexGuard<'static, ()>, String> {
    loop {
        match PRIVATE_SNAPSHOT_BUILD.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
            Err(TryLockError::WouldBlock) => {
                backfill_wait(std::time::Duration::from_millis(10), cancelled)?;
            }
        }
    }
}

#[cfg(test)]
static PRIVATE_SNAPSHOT_BUILDS: Mutex<std::collections::BTreeMap<String, u64>> =
    Mutex::new(std::collections::BTreeMap::new());

#[cfg(test)]
fn count_private_snapshot_build(db_url: &str) {
    *PRIVATE_SNAPSHOT_BUILDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(db_url.to_string())
        .or_default() += 1;
}

#[cfg(test)]
fn private_snapshot_builds(db_url: &str) -> u64 {
    PRIVATE_SNAPSHOT_BUILDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(db_url)
        .copied()
        .unwrap_or(0)
}

/// Record the live source revision without indexing anything (br-ekdk1). A
/// moved clock invalidates cached result sets, so the result cache may be
/// consulted before [`search_database_with_cx`] runs the query's own catch-up; the
/// source is identified exactly as that catch-up identifies it.
pub(crate) fn observe_live_source_revision(
    cx: Option<&asupersync::Cx>,
    db_url: &str,
) -> Result<(), String> {
    let cancelled = cx.map(|cx| cx as &dyn BackfillCancellation);
    backfill_checkpoint(cancelled)?;
    let Some(bridge) = get_bridge() else {
        return Ok(());
    };
    let Some(db_path) = resolve_search_sqlite_path_from_database_url(db_url) else {
        return Ok(());
    };
    if !bridge.publish_source_state {
        return Ok(());
    }
    let conn = open_backfill_conn_with_cancellation(&db_path, cancelled)?;
    let generation = crate::queries::db_generation_id_conn(&conn);
    let clock = lexical_change_clock_with_cancellation(&conn, cancelled)?;
    observe_lexical_source(
        &bridge,
        ObservedLexicalSource {
            file_fingerprint: sqlite_file_backfill_fingerprint(&db_path),
            memory: false,
            path: db_path,
            generation,
            clock,
        },
    );
    Ok(())
}

/// Refresh and collect candidates while holding the same source operation
/// lock. If another mailbox switched the global bridge after service bootstrap,
/// use a private index rather than publishing this source into its directory.
pub(crate) fn search_database_with_cx(
    cx: &asupersync::Cx,
    pool: &crate::DbPool,
    db_url: &str,
    expected_index_dir: &Path,
    query: &PlannerQuery,
    canonical_candidates: bool,
) -> Result<Option<Vec<PlannerResult>>, String> {
    search_database_inner(
        Some(cx),
        Some(pool),
        db_url,
        expected_index_dir,
        query,
        canonical_candidates,
    )
}

#[cfg(test)]
fn search_database(
    db_url: &str,
    expected_index_dir: &Path,
    query: &PlannerQuery,
) -> Result<Option<Vec<PlannerResult>>, String> {
    search_database_inner(None, None, db_url, expected_index_dir, query, false)
}

fn search_database_inner(
    cx: Option<&asupersync::Cx>,
    pool: Option<&crate::DbPool>,
    db_url: &str,
    expected_index_dir: &Path,
    query: &PlannerQuery,
    canonical_candidates: bool,
) -> Result<Option<Vec<PlannerResult>>, String> {
    let cancelled = cx.map(|cx| cx as &dyn BackfillCancellation);
    backfill_checkpoint(cancelled)?;
    let Some(bridge) = get_bridge() else {
        return Ok(None);
    };
    let arrival = bridge.catch_ups_started.load(Ordering::Acquire);
    let source_guard = backfill_source_lock(&bridge, cancelled)?;
    if let Some(pool) = pool {
        pool.verify_sqlite_authority("request lexical source admission")
            .map_err(|error| error.to_string())?;
    }
    let db_path = resolve_search_sqlite_path_from_database_url(db_url);
    let foreign_marker = read_backfill_state(&bridge)
        .is_some_and(|state| db_path.as_deref().is_some_and(|path| path != state.db_path));
    if !same_index_dir(bridge.index_dir(), expected_index_dir) || foreign_marker {
        drop(source_guard);
        return search_private_snapshot(cx, db_url, query).map(Some);
    }
    release_idle_private_snapshot_indexes();
    // Searches queued behind one catch-up share it (br-ekdk1) instead of each
    // committing the index again in turn.
    if !mcp_agent_mail_core::disk::is_sqlite_memory_database_url(db_url)
        && bridge.catch_up_completed.load(Ordering::Acquire) <= arrival
    {
        let started = bridge.catch_ups_started.fetch_add(1, Ordering::AcqRel) + 1;
        with_backfill_source_retry_cancellable(cancelled, || {
            backfill_into_bridge_locked_with_opener(
                &bridge,
                db_url,
                None,
                |path| {
                    if let Some(pool) = pool {
                        pool.verify_sqlite_authority("request lexical source")
                            .map_err(|error| error.to_string())?;
                    }
                    open_backfill_conn_with_cancellation(path, cancelled)
                },
                WriterBusyPolicy::Retry,
                cancelled,
            )
        })?;
        bridge.catch_up_completed.store(started, Ordering::Release);
    }
    backfill_checkpoint(cancelled)?;
    let results = bridge.search_inner(query, canonical_candidates)?;
    backfill_checkpoint(cancelled)?;
    Ok(Some(results))
}

fn backfill_into_bridge(
    bridge: &TantivyBridge,
    db_url: &str,
    identity_path: Option<&str>,
) -> Result<(usize, usize), String> {
    let _source_guard = backfill_source_lock(bridge, None)?;
    backfill_into_bridge_locked(bridge, db_url, identity_path)
}

#[allow(clippy::too_many_lines)]
fn backfill_into_bridge_locked(
    bridge: &TantivyBridge,
    db_url: &str,
    identity_path: Option<&str>,
) -> Result<(usize, usize), String> {
    backfill_into_bridge_locked_with_opener(
        bridge,
        db_url,
        identity_path,
        open_backfill_conn,
        WriterBusyPolicy::Retry,
        None,
    )
}

#[allow(clippy::too_many_lines)]
fn backfill_into_bridge_locked_with_opener(
    bridge: &TantivyBridge,
    db_url: &str,
    identity_path: Option<&str>,
    open_connection: impl Fn(&str) -> Result<crate::DbConnGuard, String>,
    writer_busy: WriterBusyPolicy,
    cancelled: Option<&dyn BackfillCancellation>,
) -> Result<(usize, usize), String> {
    const FETCH_BATCH_SIZE: i64 = 500;
    // A failed refresh cannot leave an older capability proof. Keep usable
    // generation and exact coverage distinct while checking a possible tail.
    struct RefreshProof<'a> {
        bridge: &'a TantivyBridge,
        completed: bool,
    }
    impl Drop for RefreshProof<'_> {
        fn drop(&mut self) {
            if !self.completed {
                self.bridge.revoke_source_proof();
            }
        }
    }
    let mut refresh_proof = RefreshProof {
        bridge,
        completed: false,
    };
    backfill_checkpoint(cancelled)?;

    // Open a sync connection via FrankenSQLite.
    let db_path_owned = if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(db_url) {
        ":memory:".to_string()
    } else if let Some(path) = resolve_search_sqlite_path_from_database_url(db_url) {
        path
    } else {
        db_url.to_string()
    };
    let db_path = &db_path_owned;
    let identity_path = identity_path.unwrap_or(db_path);
    if identity_path != db_path && bridge.publish_source_state {
        return Err("private snapshots cannot publish into the shared lexical index".to_string());
    }

    // Only a live source may write a durable marker under its identity path.
    let db_fingerprint = sqlite_file_backfill_fingerprint(identity_path);
    // The main file can remain unchanged while committed edits live in WAL.
    // File metadata is only a diagnostic hint; read the transactional clock.

    // br-5u3w5: the bespoke bootstrap open races live pool connections on the
    // same WAL mailbox and can surface "database is busy" — retry it on the
    // bootstrap budget instead of failing the whole bootstrap.
    let mut conn = open_connection(db_path)?;
    backfill_checkpoint(cancelled)?;

    if !backfill_table_exists(&conn, "messages", cancelled)? {
        if db_path != ":memory:" {
            return Err(format!(
                "backfill: source DB {db_path} has no messages table"
            ));
        }
        let index_stats = fetch_index_message_stats(bridge)?;
        if index_stats.count > 0 {
            with_tantivy_writer_policy(bridge, writer_busy, cancelled, |writer| {
                backfill_checkpoint(cancelled)?;
                writer
                    .delete_all_documents()
                    .map_err(|e| format!("Tantivy delete_all_documents error: {e}"))?;
                writer
                    .commit()
                    .map_err(|e| format!("Tantivy commit error: {e}"))?;
                Ok(())
            })?;
            crate::search_service::invalidate_search_cache(
                crate::search_cache::InvalidationTrigger::IndexUpdate,
            );
        }
        tracing::info!("backfill: messages table missing, treating database as empty");
        refresh_index_health_metrics(bridge);
        return Ok((0, 0));
    }

    backfill_checkpoint(cancelled)?;
    // One read snapshot for the generation, change clock, watermark, message
    // stats and scan. Reading generation before BEGIN could pair an older
    // identity with a newer clock at the unchanged-marker early return.
    conn.execute_sync("BEGIN DEFERRED", &[])
        .map_err(|error| format!("backfill read transaction: {error}"))?;
    let db_generation = crate::queries::db_generation_id_conn(&conn);
    let change_clock = lexical_change_clock_with_cancellation(&conn, cancelled)?;
    let legacy_digest = if change_clock.is_none() {
        Some(legacy_backfill_content_digest(&conn, cancelled)?)
    } else {
        None
    };
    let source = ObservedLexicalSource {
        path: identity_path.to_string(),
        generation: db_generation.clone(),
        clock: change_clock,
        memory: db_path == ":memory:",
        file_fingerprint: db_fingerprint,
    };
    observe_lexical_source(bridge, source.clone());
    let message_watermark = fetch_db_message_watermark(&conn, cancelled)?;
    let current_index_fingerprint = index_meta_fingerprint(bridge);
    let previous_state = read_backfill_state(bridge);
    backfill_checkpoint(cancelled)?;
    let source_file_replaced = previous_state.as_ref().is_some_and(|state| {
        db_fingerprint
            .is_none_or(|current| !same_backfill_source_file(state.db_fingerprint, current))
    });
    if let Some(state) = previous_state.as_ref()
        && !source_file_replaced
        && state.db_path == identity_path
        && state.db_generation == db_generation
        && change_clock.is_some()
        && state.change_clock == change_clock
        && state.message_watermark == message_watermark
        && state.index_stats == state.db_stats
        && current_index_fingerprint.is_some()
        && state.index_meta_fingerprint == current_index_fingerprint
    {
        // Counters establish unchanged contents within the same source file.
        // A restored copy must rebuild even if it carries identical counters.
        if let Some(fingerprint) = db_fingerprint
            && state.db_fingerprint != fingerprint
        {
            write_backfill_state(
                bridge,
                identity_path,
                fingerprint,
                db_generation.as_deref(),
                state.db_stats,
                state.message_watermark,
                change_clock,
                current_index_fingerprint,
                state.index_stats,
            );
        }
        tracing::info!(
            message_seq = message_watermark.sequence,
            message_max_id = message_watermark.max_id,
            "backfill: lexical change clock unchanged, skipping"
        );
        refresh_index_health_metrics(bridge);
        record_verified_source(bridge, source);
        refresh_proof.completed = true;
        return Ok((
            0,
            usize::try_from(state.db_stats.count).unwrap_or(usize::MAX),
        ));
    }

    // The unchanged marker is the only exact proof reusable before planning.
    *bridge
        .verified_source
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let db_stats = fetch_db_message_stats(&conn, cancelled)?;
    let index_stats = fetch_index_message_stats(bridge)?;
    backfill_checkpoint(cancelled)?;
    if previous_state.as_ref().is_some_and(|state| {
        state.index_stats == state.db_stats
            && (index_stats.count < state.index_stats.count
                || index_stats.max_id < state.index_stats.max_id)
    }) {
        // A lost suffix can look like an ordinary append to the planner.
        // Its count/max deficit still proves previously indexed content was
        // lost, so it cannot retain availability while awaiting repair.
        bridge.revoke_source_proof();
    }
    // A marker written for another mailbox path or another generation of
    // this mailbox means the indexed documents belong to a database whose
    // numeric ids cannot be trusted against this one, however similar the
    // counts look: rebuild instead of appending.
    let identity_changed = previous_state.as_ref().is_some_and(|state| {
        state.db_path != identity_path || state.db_generation != db_generation
    });
    let append_only_since_marker = match (previous_state.as_ref(), change_clock) {
        (Some(state), Some(clock)) => state.change_clock.is_some_and(|previous| {
            previous.rewrite_revision == clock.rewrite_revision
                && clock
                    .revision
                    .checked_sub(previous.revision)
                    .and_then(|delta| u64::try_from(delta).ok())
                    .zip(db_stats.count.checked_sub(state.db_stats.count))
                    .is_some_and(|(revision_delta, row_delta)| revision_delta == row_delta)
                && db_stats.max_id >= state.db_stats.max_id
        }),
        _ => false,
    };
    let plan = if identity_changed || source_file_replaced || !append_only_since_marker {
        tracing::info!(
            identity_path,
            previous_db_path = previous_state.as_ref().map(|state| state.db_path.as_str()),
            previous_generation = previous_state
                .as_ref()
                .and_then(|state| state.db_generation.as_deref()),
            current_generation = db_generation.as_deref(),
            "backfill: source identity or existing documents changed; rebuilding the index"
        );
        BackfillPlan::FullRebuild
    } else {
        // The clock delta must equal the row-count delta before treating
        // inserts as appends: INSERT OR REPLACE can preserve count/max-ID
        // without firing a DELETE trigger. Already-ingested pure appends may
        // legitimately yield Skip here.
        match choose_backfill_plan(&conn, db_stats, index_stats, cancelled)? {
            BackfillPlan::FullRebuild => {
                // br-kp1in.18: indexes written by versions that indexed some
                // deliveries live and skipped others (source lock busy) have
                // holes above the marker that the tail count reads as damage.
                // Rows up to the marker are unchanged (append-only clock) and
                // were fully indexed when it was written. Verify that prefix
                // still survives before resuming after it; upserts make tail
                // overlap harmless. A delivery that commits after a higher id was
                // already indexed leaves a hole below the marker instead,
                // which the recent-hole plan repairs.
                match marker_resume_plan(
                    &conn,
                    bridge,
                    db_stats,
                    previous_state.as_ref(),
                    cancelled,
                )? {
                    Some(plan) => plan,
                    None => {
                        recent_hole_repair_plan(&conn, bridge, db_stats, index_stats, cancelled)?
                            .unwrap_or(BackfillPlan::FullRebuild)
                    }
                }
            }
            plan => plan,
        }
    };

    if matches!(plan, BackfillPlan::Skip) {
        backfill_checkpoint(cancelled)?;
        tracing::info!(
            db_count = db_stats.count,
            db_max_id = db_stats.max_id,
            index_count = index_stats.count,
            index_max_id = index_stats.max_id,
            "backfill: Tantivy index already up-to-date, skipping"
        );
        if let Some(fingerprint) = sqlite_file_backfill_fingerprint(identity_path) {
            write_backfill_state(
                bridge,
                identity_path,
                fingerprint,
                db_generation.as_deref(),
                db_stats,
                message_watermark,
                change_clock,
                current_index_fingerprint,
                index_stats,
            );
        }
        refresh_index_health_metrics(bridge);
        record_verified_source(bridge, source);
        refresh_proof.completed = true;
        return Ok((0, usize::try_from(db_stats.count).unwrap_or(usize::MAX)));
    }

    // The source mutex serializes scans. The guard also clears activity after
    // cancellation or a rejected publication, without certifying freshness.
    struct BackfillActivity<'a>(&'a AtomicBool);
    impl Drop for BackfillActivity<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    if matches!(plan, BackfillPlan::FullRebuild) {
        *bridge
            .available_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
    bridge.backfill_in_progress.store(true, Ordering::Release);
    let _activity = BackfillActivity(&bridge.backfill_in_progress);

    let handles = bridge.handles();
    let scan_max_id = i64::try_from(db_stats.max_id)
        .map_err(|_| "backfill maximum message ID exceeds SQLite integer range".to_string())?;

    // Paged reads avoid loading the full mailbox into memory during startup.
    // Keep this query JOIN-free to avoid parity-cert fallback overhead on
    // FrankenSQLite for join-heavy startup scans. Bound this pass by the
    // initial maximum ID so a stream of new deliveries cannot extend it
    // indefinitely; the source seal rejects drift and a later pass catches up.
    let sql = "SELECT id, project_id, sender_id, subject, body_md, \
               thread_id, importance, created_ts \
               FROM messages \
               WHERE id > ? AND id <= ? \
               ORDER BY id \
               LIMIT ?";
    let sender_name_map =
        fetch_id_text_map(&conn, "SELECT id, name AS value FROM agents", cancelled)?;
    let project_slug_map =
        fetch_id_text_map(&conn, "SELECT id, slug AS value FROM projects", cancelled)?;
    backfill_checkpoint(cancelled)?;

    let mut last_id = match plan {
        BackfillPlan::Incremental { start_after_id } => start_after_id,
        BackfillPlan::Skip | BackfillPlan::FullRebuild => 0_i64,
    };
    let scan_start_after = last_id;
    let total_indexed = with_tantivy_writer_policy(bridge, writer_busy, cancelled, |writer| {
        backfill_checkpoint(cancelled)?;
        if matches!(plan, BackfillPlan::FullRebuild) {
            writer
                .delete_all_documents()
                .map_err(|e| format!("Tantivy delete_all_documents error: {e}"))?;
        }

        let mut total_indexed = 0_usize;
        loop {
            backfill_checkpoint(cancelled)?;
            // br-5u3w5: the page scan runs while live workers keep
            // committing, and the engine's busy verdict here is FAIL-FAST —
            // it is not absorbed by busy_timeout and was observed to stay
            // pinned to one connection's admission state for a whole
            // multi-second write burst (every instant retry on the same
            // connection failed identically). Retry on the bootstrap budget
            // and re-open the connection between attempts so each retry
            // re-admits with a fresh snapshot instead of re-asking a stuck
            // one.
            let mut scan_retries = 0_usize;
            let rows = loop {
                backfill_checkpoint(cancelled)?;
                match conn.query_sync(
                    sql,
                    &[
                        Value::BigInt(last_id),
                        Value::BigInt(scan_max_id),
                        Value::BigInt(FETCH_BATCH_SIZE),
                    ],
                ) {
                    Ok(rows) => break rows,
                    Err(err) => {
                        let message = err.to_string();
                        if legacy_digest.is_some()
                            || !crate::error::is_lock_error(&message)
                            || scan_retries >= BOOTSTRAP_LOCK_MAX_RETRIES
                        {
                            return Err(format!("backfill: query failed: {err}"));
                        }
                        let delay = bootstrap_lock_retry_delay(scan_retries);
                        tracing::warn!(
                            error = %message,
                            retry = scan_retries + 1,
                            max_retries = BOOTSTRAP_LOCK_MAX_RETRIES,
                            delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                            "backfill page scan hit lock/busy error; retrying on a fresh connection"
                        );
                        backfill_wait(delay, cancelled)?;
                        match open_connection(db_path) {
                            Ok(fresh) => conn = fresh,
                            Err(open_error) => tracing::warn!(
                                error = %open_error,
                                "backfill page scan could not re-open a fresh connection; retrying on the existing one"
                            ),
                        }
                        scan_retries += 1;
                    }
                }
            };
            if rows.is_empty() {
                break;
            }

            for row in &rows {
                backfill_checkpoint(cancelled)?;
                let project_id = row.get_as::<i64>(1).unwrap_or(0);
                let sender_id = row.get_as::<i64>(2).unwrap_or(0);
                let project_slug = project_slug_map
                    .get(&project_id)
                    .cloned()
                    .unwrap_or_default();
                let sender_name = sender_name_map
                    .get(&sender_id)
                    .cloned()
                    .unwrap_or_else(|| UNKNOWN_SENDER_DISPLAY.to_string());
                let msg = IndexableMessage {
                    id: row.get_as::<i64>(0).unwrap_or(0),
                    project_id,
                    project_slug,
                    sender_name,
                    subject: row.get_as::<String>(3).unwrap_or_default(),
                    body_md: row.get_as::<String>(4).unwrap_or_default(),
                    thread_id: row.get_as::<Option<String>>(5).unwrap_or_default(),
                    importance: row
                        .get_as::<String>(6)
                        .unwrap_or_else(|_| "normal".to_string()),
                    created_ts: row.get_as::<i64>(7).unwrap_or(0),
                };
                // A live ingester may have committed this tail ID after the
                // stats probe but before we acquired the retained writer.
                // Upsert keeps that race from duplicating a document.
                upsert_indexable_message(writer, handles, &msg)?;
                total_indexed += 1;
                if msg.id > last_id {
                    last_id = msg.id;
                }
            }
            #[cfg(test)]
            BACKFILL_SCAN_OBSERVER.with(|observer| {
                if let Some(observer) = observer.borrow_mut().as_mut() {
                    observer(total_indexed);
                }
            });
        }

        // Tantivy spills buffered segments at its memory limit without making
        // them searchable. Publish once, after every page has succeeded and
        // a fresh source connection confirms the scan did not cross a write.
        // The original revision goes into the marker: a later source commit
        // remains visible as drift on the next check.
        backfill_checkpoint(cancelled)?;
        let seal = open_connection(db_path)?;
        if let Some(expected) = legacy_digest {
            seal.execute_sync("BEGIN DEFERRED", &[])
                .map_err(|error| format!("legacy backfill seal transaction: {error}"))?;
            if legacy_backfill_content_digest(&seal, cancelled)? != expected {
                return Err(BACKFILL_SOURCE_CHANGED.to_string());
            }
        }
        let seal_clock = lexical_change_clock_with_cancellation(&seal, cancelled)?;
        let source_unchanged_for_scan = seal_clock == change_clock
            || only_appends_outside_scanned_range(
                &seal,
                change_clock,
                db_stats.count,
                (scan_start_after, scan_max_id),
                total_indexed,
                cancelled,
            )?;
        if !source_unchanged_for_scan
            || crate::queries::db_generation_id_conn(&seal) != db_generation
            || db_fingerprint.is_some_and(|initial| {
                sqlite_file_backfill_fingerprint(db_path)
                    .is_none_or(|current| !same_backfill_source_file(initial, current))
            })
        {
            return Err(BACKFILL_SOURCE_CHANGED.to_string());
        }
        backfill_checkpoint(cancelled)?;
        writer
            .commit()
            .map_err(|e| format!("Tantivy commit error: {e}"))?;
        if seal_clock != change_clock {
            // This pass covered its initial bounded snapshot, but it also
            // observed a newer safe append tail. Keep that observation so
            // maintenance knows another catch-up is needed immediately.
            // Only the original covered clock is certified below.
            let mut observed_at_seal = source.clone();
            observed_at_seal.clock = seal_clock;
            observe_lexical_source(bridge, observed_at_seal);
        }
        Ok(total_indexed)
    })?;

    backfill_checkpoint(cancelled)?;
    refresh_index_health_metrics(bridge);
    if bridge.publish_source_state {
        crate::search_service::invalidate_search_cache(
            crate::search_cache::InvalidationTrigger::IndexUpdate,
        );
    }

    let final_index_stats = fetch_index_message_stats(bridge)?;
    backfill_checkpoint(cancelled)?;
    if final_index_stats != db_stats {
        return Err(format!(
            "backfill index coverage differs from its source snapshot: source={db_stats:?}, index={final_index_stats:?}"
        ));
    }
    if let Some(fingerprint) = sqlite_file_backfill_fingerprint(identity_path) {
        write_backfill_state(
            bridge,
            identity_path,
            fingerprint,
            db_generation.as_deref(),
            db_stats,
            message_watermark,
            change_clock,
            index_meta_fingerprint(bridge),
            final_index_stats,
        );
    }

    match plan {
        BackfillPlan::Incremental { start_after_id } => tracing::info!(
            total_indexed,
            start_after_id,
            db_count = db_stats.count,
            index_count_before = index_stats.count,
            "backfill: incrementally indexed new messages"
        ),
        BackfillPlan::FullRebuild => tracing::info!(
            total_indexed,
            db_count = db_stats.count,
            index_count_before = index_stats.count,
            "backfill: Tantivy index rebuilt from database"
        ),
        BackfillPlan::Skip => {}
    }

    record_verified_source(bridge, source);
    refresh_proof.completed = true;
    Ok((total_indexed, 0))
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{LazyLock, Mutex};

    static BRIDGE_TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
    use crate::search_planner::{DocKind, SearchQuery as PlannerQuery, TextFieldScope};
    use tantivy::{TantivyDocument, doc};

    fn setup_bridge_with_docs() -> TantivyBridge {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        writer
            .add_document(doc!(
                handles.id => 1u64,
                handles.doc_kind => "message",
                handles.subject => "Migration plan review",
                handles.body => "Here is the plan for DB migration to v3",
                handles.sender => "BlueLake",
                handles.project_slug => "backend",
                handles.project_id => 1u64,
                handles.thread_id => "br-100",
                handles.importance => "high",
                handles.created_ts => 1_000_000_000_000i64
            ))
            .unwrap();
        writer
            .add_document(doc!(
                handles.id => 2u64,
                handles.doc_kind => "message",
                handles.subject => "Deployment checklist",
                handles.body => "Steps for deploying the new search engine",
                handles.sender => "RedPeak",
                handles.project_slug => "backend",
                handles.project_id => 1u64,
                handles.thread_id => "br-200",
                handles.importance => "normal",
                handles.created_ts => 2_000_000_000_000i64
            ))
            .unwrap();
        writer
            .add_document(doc!(
                handles.id => 3u64,
                handles.doc_kind => "message",
                handles.subject => "Critical hotfix required",
                handles.body => "Urgent fix needed for login auth flow",
                handles.sender => "BlueLake",
                handles.project_slug => "frontend",
                handles.project_id => 2u64,
                handles.thread_id => "br-300",
                handles.importance => "urgent",
                handles.created_ts => 3_000_000_000_000i64
            ))
            .unwrap();
        writer.commit().unwrap();

        bridge
    }

    #[test]
    fn gh382_canonical_candidates_keep_filters_scores_and_defer_payloads() {
        let bridge = setup_bridge_with_docs();
        for query in [
            PlannerQuery::messages("migration", 1),
            PlannerQuery::messages("plan OR search", 1),
            PlannerQuery {
                direction: Some(Direction::Outbox),
                agent_name: Some("BlueLake".into()),
                ..PlannerQuery::messages("plan", 1)
            },
            PlannerQuery {
                importance: vec![Importance::Urgent],
                ..PlannerQuery::messages("fix", 2)
            },
        ] {
            let rich = bridge.search(&query);
            let lean = bridge.search_inner(&query, true).unwrap();
            assert!(!rich.is_empty(), "fixture must match");
            assert_eq!(
                lean.iter()
                    .map(|hit| (hit.id, hit.score.map(f64::to_bits)))
                    .collect::<Vec<_>>(),
                rich.iter()
                    .map(|hit| (hit.id, hit.score.map(f64::to_bits)))
                    .collect::<Vec<_>>()
            );
            assert!(lean.iter().all(|hit| hit.body.is_empty()
                && hit.title.is_empty()
                && hit.from_agent.is_none()));
        }
    }

    #[test]
    fn gh382_request_deadline_leaves_source_and_writer_locks_owned() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "commonmail", "body", "normal", "thread")],
        );
        init_bridge(index.path()).unwrap();
        let bridge = get_bridge().unwrap();
        for hold_source in [true, false] {
            let source_lock = hold_source.then(|| bridge.source_operation.lock().unwrap());
            let writer_lock = (!hold_source).then(|| bridge.writer.lock().unwrap());
            let worker_path = path.clone();
            let index_path = index.path().to_path_buf();
            let (parked_tx, parked_rx) = std::sync::mpsc::channel();
            let (finished_tx, finished_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                    .build()
                    .unwrap();
                let budget = asupersync::Budget::new().with_timeout(
                    asupersync::time::wall_now(),
                    std::time::Duration::from_secs(2),
                );
                let cx = runtime.request_cx_with_budget(budget);
                let remaining = crate::search_service::request_budget_remaining_ms(&cx).unwrap();
                assert!(remaining > 0 && remaining <= 2_000);
                assert!(crate::search_service::check_lexical_request(&cx).is_ok());
                BACKFILL_LOCK_WAIT_OBSERVER.with(|observer| {
                    *observer.borrow_mut() = Some(Box::new(move |lock| {
                        let _ = parked_tx.send(lock);
                    }));
                });
                let result = search_database_inner(
                    Some(&cx),
                    None,
                    &worker_path,
                    &index_path,
                    &PlannerQuery::messages("commonmail", 1),
                    true,
                );
                finished_tx.send(result).unwrap();
            });
            let parked = parked_rx.recv_timeout(std::time::Duration::from_secs(5));
            let result = finished_rx.recv_timeout(std::time::Duration::from_secs(3));
            // Release before asserting/joining so a regression fails rather
            // than leaving a blocked background task after the test.
            drop(source_lock);
            drop(writer_lock);
            worker.join().unwrap();
            assert_eq!(
                parked.unwrap(),
                if hold_source { "source" } else { "writer" }
            );
            let error = result
                .expect("request deadline must stop a contended local wait")
                .unwrap_err();
            assert!(
                error.contains("budget exhausted") || error.contains("cancelled"),
                "{error}"
            );
        }
        assert!(!bridge.backfill_in_progress());
        assert!(!backfill_state_path(&bridge).exists());
        assert_eq!(backfill_from_db(&path).unwrap(), (1, 0));
        assert_eq!(
            bridge.search(&PlannerQuery::messages("commonmail", 1))[0].id,
            1
        );
        reset_bridge_for_tests();
    }

    fn gh382_install_lexical_clock(conn: &DbConn) {
        for migration in crate::schema::schema_migrations()
            .into_iter()
            .filter(|migration| {
                migration.id.starts_with("v29_")
                    || migration.id == "v36_relevant_lexical_identity_changes"
            })
        {
            for sql in crate::schema::migration_sql_statements(&migration) {
                conn.execute_sync(sql, &[]).unwrap();
            }
        }
        conn.execute_sync(
            "CREATE TABLE db_identity(singleton INTEGER PRIMARY KEY, generation_id TEXT NOT NULL)",
            &[],
        )
        .unwrap();
        conn.execute_sync("INSERT INTO db_identity VALUES(0,'gh382-generation')", &[])
            .unwrap();
    }

    #[test]
    fn gh382_unrelated_registration_keeps_real_backfill_index_unchanged() {
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "commonmail", "body", "normal", "thread")],
        );
        let conn = crate::guard_db_conn(DbConn::open_file(&path).unwrap(), "gh382 clock fixture");
        gh382_install_lexical_clock(&conn);
        let bridge = TantivyBridge::open(index.path()).unwrap();
        assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (1, 0));
        let index_before = std::fs::read(index.path().join("meta.json")).unwrap();
        let clock_before = lexical_change_clock(&conn).unwrap();
        conn.execute_sync(
            "INSERT INTO agents(id,project_id,name) VALUES(2,1,'UnusedSender')",
            &[],
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO projects(id,slug,human_key,created_at) VALUES(2,'unused','unused',0)",
            &[],
        )
        .unwrap();
        conn.execute_sync("UPDATE agents SET name=name WHERE id=1", &[])
            .unwrap();
        assert_eq!(lexical_change_clock(&conn).unwrap(), clock_before);
        assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (0, 1));
        assert_eq!(
            std::fs::read(index.path().join("meta.json")).unwrap(),
            index_before
        );
        assert!(bridge.source_is_verified(&path, Some("gh382-generation")));

        conn.execute_sync("UPDATE agents SET name='RenamedSender' WHERE id=1", &[])
            .unwrap();
        let changed = lexical_change_clock(&conn).unwrap().unwrap();
        observe_pool_source(
            &bridge,
            &path,
            Some("gh382-generation"),
            changed.revision,
            changed.rewrite_revision,
            false,
        );
        assert!(!bridge.source_is_verified(&path, Some("gh382-generation")));
        assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (1, 0));
        assert_eq!(
            bridge.search(&PlannerQuery::messages("commonmail", 1))[0]
                .from_agent
                .as_deref(),
            Some("RenamedSender")
        );
    }

    #[test]
    fn gh382_available_generation_rejects_clock_rollback_and_missing_file_identity() {
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "commonmail", "body", "normal", "thread")],
        );
        let conn =
            crate::guard_db_conn(DbConn::open_file(&path).unwrap(), "gh382 rollback fixture");
        gh382_install_lexical_clock(&conn);
        conn.execute_sync(
            "UPDATE lexical_change_clock SET revision=5,rewrite_revision=1",
            &[],
        )
        .unwrap();
        let bridge = TantivyBridge::open(index.path()).unwrap();
        backfill_into_bridge(&bridge, &path, None).unwrap();
        assert!(bridge.source_is_available(&path, Some("gh382-generation")));
        {
            let _observed = bridge.observed_source.read().unwrap();
            let _available = bridge.available_source.read().unwrap();
            let _verified = bridge.verified_source.read().unwrap();
            assert!(bridge.source_is_available(&path, Some("gh382-generation")));
            assert!(bridge.source_is_verified(&path, Some("gh382-generation")));
        }
        {
            let _writer = bridge.observed_source.write().unwrap();
            assert!(!bridge.source_is_available(&path, Some("gh382-generation")));
            assert!(!bridge.source_is_verified(&path, Some("gh382-generation")));
        }
        bridge.revoke_source_proof_for("/unrelated-mailbox", Some("gh382-generation"));
        bridge.revoke_source_proof_for(&path, Some("another-generation"));
        assert!(bridge.source_is_available(&path, Some("gh382-generation")));
        assert!(bridge.source_is_verified(&path, Some("gh382-generation")));
        bridge.revoke_source_proof_for(&path, Some("gh382-generation"));
        assert!(!bridge.source_is_available(&path, Some("gh382-generation")));
        assert!(!bridge.source_is_verified(&path, Some("gh382-generation")));
        assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (0, 1));
        observe_pool_source(&bridge, &path, Some("gh382-generation"), 4, 1, false);
        assert!(!bridge.source_is_available(&path, Some("gh382-generation")));
        observe_pool_source(&bridge, &path, Some("gh382-generation"), 6, 1, false);
        assert!(bridge.source_is_available(&path, Some("gh382-generation")));
        assert!(!bridge.source_is_verified(&path, Some("gh382-generation")));
        let missing = source
            .path()
            .join("missing.sqlite3")
            .to_str()
            .unwrap()
            .to_string();
        observe_pool_source(&bridge, &missing, Some("gh382-generation"), 6, 1, false);
        assert!(!bridge.source_is_available(&missing, Some("gh382-generation")));
    }

    #[test]
    fn gh382_append_during_scan_retains_known_catch_up_requirement() {
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "initialmail", "body", "normal", "thread")],
        );
        let conn = crate::guard_db_conn(
            DbConn::open_file(&path).unwrap(),
            "gh382 append seal fixture",
        );
        gh382_install_lexical_clock(&conn);
        let bridge = TantivyBridge::open(index.path()).unwrap();
        assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (1, 0));
        conn.execute_sync("BEGIN IMMEDIATE", &[]).unwrap();
        for id in 2..=501 {
            conn.execute_sync(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                 VALUES(?,1,1,'batchmail','body',1000000)",
                &[Value::BigInt(id)],
            )
            .unwrap();
        }
        conn.execute_sync("COMMIT", &[]).unwrap();
        let committed = std::rc::Rc::new(std::cell::Cell::new(false));
        BACKFILL_SCAN_OBSERVER.with(|observer| {
            let committed = committed.clone();
            *observer.borrow_mut() = Some(Box::new(move |indexed| {
                if indexed >= 500 && !committed.replace(true) {
                    conn.execute_sync(
                        "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                         VALUES(1000,1,1,'latearrival','committed during scan',2000000)",
                        &[],
                    )
                    .unwrap();
                }
            }));
        });
        let result = backfill_into_bridge(&bridge, &path, None);
        BACKFILL_SCAN_OBSERVER.with(|observer| {
            observer.borrow_mut().take();
        });
        assert!(
            committed.get(),
            "the concurrent append must actually commit"
        );
        assert_eq!(result.unwrap(), (500, 0));
        assert!(bridge.source_is_available(&path, Some("gh382-generation")));
        assert!(
            !bridge.source_is_verified(&path, Some("gh382-generation")),
            "the seal saw a newer tail that this pass did not cover"
        );
        assert!(
            bridge
                .search(&PlannerQuery::messages("latearrival", 1))
                .is_empty()
        );
        assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (1, 0));
        assert!(bridge.source_is_available(&path, Some("gh382-generation")));
        assert!(bridge.source_is_verified(&path, Some("gh382-generation")));
        assert_eq!(
            bridge.search(&PlannerQuery::messages("latearrival", 1))[0].id,
            1000
        );
    }

    #[test]
    fn gh382_failed_repair_revokes_unchanged_source_readiness_proof() {
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "commonmail", "body", "normal", "thread")],
        );
        let conn = crate::guard_db_conn(DbConn::open_file(&path).unwrap(), "gh382 repair fixture");
        gh382_install_lexical_clock(&conn);
        let bridge = Arc::new(TantivyBridge::open(index.path()).unwrap());
        backfill_into_bridge(&bridge, &path, None).unwrap();
        assert!(bridge.source_is_verified(&path, Some("gh382-generation")));
        let clock = lexical_change_clock(&conn).unwrap().unwrap();
        // A nonlexical write/checkpoint changes file metadata, not the source
        // identity or indexed fields.
        conn.execute_sync("UPDATE agents SET last_active_ts=123456 WHERE id=1", &[])
            .unwrap();
        conn.execute_raw("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        observe_pool_source(
            &bridge,
            &path,
            Some("gh382-generation"),
            clock.revision,
            clock.rewrite_revision,
            false,
        );
        #[cfg(unix)]
        assert!(bridge.source_is_verified(&path, Some("gh382-generation")));

        // Damage the local index without modifying the source. A failed
        // repair must not retain the previous same-clock readiness proof.
        with_tantivy_writer_policy(&bridge, WriterBusyPolicy::Retry, None, |writer| {
            writer
                .delete_all_documents()
                .map_err(|error| error.to_string())?;
            writer.commit().map_err(|error| error.to_string())?;
            Ok(())
        })
        .unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let writer_lock = bridge.writer.lock().unwrap();
        BACKFILL_LOCK_WAIT_OBSERVER.with(|observer| {
            let cancelled = Arc::clone(&cancelled);
            let bridge = Arc::clone(&bridge);
            let path = path.clone();
            *observer.borrow_mut() = Some(Box::new(move |lock| {
                assert_eq!(lock, "writer");
                assert!(
                    !bridge.source_is_available(&path, Some("gh382-generation")),
                    "known prefix loss must revoke availability before writer admission"
                );
                cancelled.store(true, Ordering::Release);
            }));
        });
        let result = backfill_into_bridge_locked_with_opener(
            &bridge,
            &path,
            None,
            open_backfill_conn,
            WriterBusyPolicy::Retry,
            Some(cancelled.as_ref()),
        );
        BACKFILL_LOCK_WAIT_OBSERVER.with(|observer| {
            observer.borrow_mut().take();
        });
        drop(writer_lock);
        assert_eq!(result.unwrap_err(), BACKFILL_CANCELLED);
        assert!(!bridge.backfill_in_progress());
        assert!(!bridge.source_is_verified(&path, Some("gh382-generation")));
        assert!(!bridge.source_is_available(&path, Some("gh382-generation")));
        assert_eq!(lexical_change_clock(&conn).unwrap(), Some(clock));
        assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (1, 0));
        assert!(bridge.source_is_verified(&path, Some("gh382-generation")));
        assert_eq!(
            bridge
                .search(&PlannerQuery::messages("commonmail", 1))
                .iter()
                .map(|result| result.id)
                .collect::<Vec<_>>(),
            vec![1],
            "the retried repair must restore searchable source content"
        );

        #[cfg(unix)]
        {
            // An actual same-generation file replacement is distinct from
            // routine checkpoint metadata churn.
            conn.execute_raw("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            drop(conn);
            let copied = source.path().join("copied.sqlite3");
            std::fs::copy(&path, &copied).unwrap();
            std::fs::rename(&path, source.path().join("previous.sqlite3")).unwrap();
            std::fs::rename(copied, &path).unwrap();
            observe_pool_source(
                &bridge,
                &path,
                Some("gh382-generation"),
                clock.revision,
                clock.rewrite_revision,
                false,
            );
            assert!(!bridge.source_is_verified(&path, Some("gh382-generation")));
        }
    }

    #[test]
    fn gh382_lost_suffix_revokes_availability_before_incremental_writer_wait() {
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[
                (1, "commonmail", "first body", "normal", "thread"),
                (2, "commonmail", "second body", "normal", "thread"),
            ],
        );
        let conn = crate::guard_db_conn(DbConn::open_file(&path).unwrap(), "gh382 lost suffix");
        gh382_install_lexical_clock(&conn);
        let bridge = Arc::new(TantivyBridge::open(index.path()).unwrap());
        assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (2, 0));
        let clock = lexical_change_clock(&conn).unwrap();
        with_tantivy_writer_policy(&bridge, WriterBusyPolicy::Retry, None, |writer| {
            writer.delete_term(Term::from_field_u64(bridge.handles().id, 2));
            writer.commit().map_err(|error| error.to_string())?;
            Ok(())
        })
        .unwrap();
        assert!(bridge.source_is_available(&path, Some("gh382-generation")));
        let cancelled = Arc::new(AtomicBool::new(false));
        let writer_lock = bridge.writer.lock().unwrap();
        BACKFILL_LOCK_WAIT_OBSERVER.with(|observer| {
            let cancelled = Arc::clone(&cancelled);
            let bridge = Arc::clone(&bridge);
            let path = path.clone();
            *observer.borrow_mut() = Some(Box::new(move |lock| {
                assert_eq!(lock, "writer");
                assert!(
                    !bridge.source_is_available(&path, Some("gh382-generation")),
                    "lost suffix must revoke availability before incremental writer admission"
                );
                cancelled.store(true, Ordering::Release);
            }));
        });
        let result = backfill_into_bridge_locked_with_opener(
            &bridge,
            &path,
            None,
            open_backfill_conn,
            WriterBusyPolicy::Retry,
            Some(cancelled.as_ref()),
        );
        BACKFILL_LOCK_WAIT_OBSERVER.with(|observer| {
            observer.borrow_mut().take();
        });
        drop(writer_lock);
        assert_eq!(result.unwrap_err(), BACKFILL_CANCELLED);
        assert!(!bridge.backfill_in_progress());
        assert!(!bridge.source_is_available(&path, Some("gh382-generation")));
        assert!(!bridge.source_is_verified(&path, Some("gh382-generation")));
        assert_eq!(lexical_change_clock(&conn).unwrap(), clock);
        assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (1, 0));
        let mut ids = bridge
            .search(&PlannerQuery::messages("commonmail", 1))
            .iter()
            .map(|result| result.id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
        assert!(bridge.source_is_verified(&path, Some("gh382-generation")));
        assert_eq!(lexical_change_clock(&conn).unwrap(), clock);
    }

    #[test]
    fn gh382_tail_resume_checks_the_committed_index_prefix() {
        for damage_prefix in [false, true] {
            let source = tempfile::tempdir().unwrap();
            let index = tempfile::tempdir().unwrap();
            let path = create_test_db(
                source.path(),
                &[
                    (1, "commonmail", "first body", "normal", "thread"),
                    (2, "commonmail", "second body", "normal", "thread"),
                ],
            );
            let conn = crate::guard_db_conn(
                DbConn::open_file(&path).unwrap(),
                "gh382 committed prefix fixture",
            );
            gh382_install_lexical_clock(&conn);
            let bridge = TantivyBridge::open(index.path()).unwrap();
            assert_eq!(backfill_into_bridge(&bridge, &path, None).unwrap(), (2, 0));
            conn.execute_sync(
                "INSERT INTO messages(id,project_id,sender_id,thread_id,subject,body_md,created_ts) \
                 VALUES(3,1,1,'thread','commonmail','tail body',3000000)",
                &[],
            )
            .unwrap();
            let clock = lexical_change_clock(&conn).unwrap();
            let tail = IndexableMessage {
                id: 3,
                project_id: 1,
                project_slug: "test-proj".to_string(),
                sender_name: "BlueLake".to_string(),
                subject: "commonmail".to_string(),
                body_md: "tail body".to_string(),
                thread_id: Some("thread".to_string()),
                importance: "normal".to_string(),
                created_ts: 3_000_000,
            };
            with_tantivy_writer_policy(&bridge, WriterBusyPolicy::Retry, None, |writer| {
                if damage_prefix {
                    writer.delete_term(Term::from_field_u64(bridge.handles().id, 1));
                }
                upsert_indexable_message(writer, bridge.handles(), &tail)?;
                writer.commit().map_err(|error| error.to_string())?;
                Ok(())
            })
            .unwrap();
            assert_eq!(
                fetch_index_message_stats(&bridge).unwrap().count,
                if damage_prefix { 2 } else { 3 },
                "a live tail can hide prefix loss behind the saved marker's count"
            );
            assert!(bridge.source_is_available(&path, Some("gh382-generation")));
            let db_stats = fetch_db_message_stats(&conn, None).unwrap();
            let state = read_backfill_state(&bridge);
            marker_resume_plan(&conn, &bridge, db_stats, state.as_ref(), None).unwrap();
            assert_eq!(
                bridge.source_is_available(&path, Some("gh382-generation")),
                !damage_prefix,
                "prefix validation must revoke known loss and preserve intact coverage"
            );
            let (indexed, _) = backfill_into_bridge(&bridge, &path, None).unwrap();
            if damage_prefix {
                assert!(indexed > 0, "damaged coverage must be repaired");
            } else {
                assert_eq!(indexed, 0, "complete live coverage needs no reindexing");
            }
            let mut ids = bridge
                .search(&PlannerQuery::messages("commonmail", 1))
                .iter()
                .map(|result| result.id)
                .collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, vec![1, 2, 3]);
            assert!(bridge.source_is_verified(&path, Some("gh382-generation")));
            assert_eq!(lexical_change_clock(&conn).unwrap(), clock);
        }
    }

    #[test]
    fn concurrent_writer_behavior() {
        let dir = tempfile::TempDir::new().unwrap();
        let bridge = TantivyBridge::open(dir.path()).unwrap();
        let _writer1 = bridge
            .index()
            .writer::<TantivyDocument>(15_000_000)
            .unwrap();
        let writer2_res = bridge.index().writer::<TantivyDocument>(15_000_000);
        assert!(
            writer2_res.is_err(),
            "second writer should fail with lock error"
        );
    }

    #[test]
    fn search_simple_term() {
        let bridge = setup_bridge_with_docs();
        let query = PlannerQuery::messages("migration", 1);
        let results = bridge.search(&query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, 1);
    }

    #[test]
    fn thread_search_uses_message_documents_and_preserves_result_kind() {
        let bridge = setup_bridge_with_docs();
        let mut query = PlannerQuery {
            doc_kind: DocKind::Thread,
            thread_id: Some("br-100".to_string()),
            ..PlannerQuery::messages("migration", 1)
        };
        for canonical_candidates in [false, true] {
            let results = bridge.search_inner(&query, canonical_candidates).unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].id, 1);
            assert_eq!(results[0].doc_kind, DocKind::Thread);
        }

        query.project_id = Some(2);
        assert!(bridge.search_inner(&query, true).unwrap().is_empty());
        query.project_id = Some(1);
        query.thread_id = Some("br-200".to_string());
        assert!(bridge.search_inner(&query, true).unwrap().is_empty());
    }

    #[test]
    fn thread_outbox_filters_sender_before_candidate_limit() {
        let bridge = setup_bridge_with_docs();
        let query = PlannerQuery {
            doc_kind: DocKind::Thread,
            limit: Some(1),
            ..PlannerQuery::messages("migration OR deployment", 1)
        };
        for canonical_candidates in [false, true] {
            let unfiltered = bridge.search_inner(&query, canonical_candidates).unwrap();
            assert_eq!(unfiltered.len(), 1);
            // Select the other sender: post-filtering a single unfiltered
            // candidate would hide this matching message entirely.
            let (sender, expected_id) = match unfiltered[0].id {
                1 => ("RedPeak", 2),
                2 => ("BlueLake", 1),
                id => panic!("unexpected project candidate {id}"),
            };
            let outbox = PlannerQuery {
                direction: Some(Direction::Outbox),
                agent_name: Some(sender.to_string()),
                ..query.clone()
            };
            let results = bridge.search_inner(&outbox, canonical_candidates).unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].id, expected_id);
            assert_eq!(results[0].doc_kind, DocKind::Thread);
        }
    }

    #[test]
    fn text_field_scope_keeps_every_term_to_its_field() {
        let bridge = setup_bridge_with_docs();
        let ids = |text: &str, scope: TextFieldScope| -> Vec<i64> {
            let mut query = PlannerQuery::messages(text, 1);
            query.text_fields = scope;
            let mut ids: Vec<i64> = bridge.search(&query).iter().map(|r| r.id).collect();
            ids.sort_unstable();
            ids
        };
        // "review" is only in message 1's subject; "steps" only in message
        // 2's body.
        assert_eq!(ids("review", TextFieldScope::SubjectAndBody), [1]);
        assert_eq!(ids("review", TextFieldScope::Subject), [1]);
        assert_eq!(ids("review", TextFieldScope::Body), [] as [i64; 0]);
        assert_eq!(ids("steps", TextFieldScope::Subject), [] as [i64; 0]);
        assert_eq!(ids("steps", TextFieldScope::Body), [2]);
        // Every word is scoped, not only the first: "engine" is in message
        // 2's body, not its subject.
        assert_eq!(ids("steps engine", TextFieldScope::Body), [2]);
        assert_eq!(
            ids("checklist engine", TextFieldScope::Subject),
            [] as [i64; 0]
        );
        // Prefix queries are scoped too.
        assert_eq!(ids("revi*", TextFieldScope::Subject), [1]);
        assert_eq!(ids("revi*", TextFieldScope::Body), [] as [i64; 0]);
    }

    #[test]
    fn search_empty_query() {
        let bridge = setup_bridge_with_docs();
        let query = PlannerQuery::messages("", 1);
        let results = bridge.search(&query);
        assert_eq!(
            results.len(),
            2,
            "Empty query with project filter should return all project documents"
        );
    }

    #[test]
    fn unsearchable_text_never_becomes_a_filter_only_search() {
        let bridge = setup_bridge_with_docs();
        for canonical_candidates in [false, true] {
            for text in ["*", "***", "!!!", "???", "()", "AND OR", "NOT", "[ ]"] {
                let query = PlannerQuery::messages(text, 1);
                assert!(
                    bridge
                        .search_inner(&query, canonical_candidates)
                        .unwrap()
                        .is_empty(),
                    "unsearchable text {text:?} must not return the whole project"
                );
            }

            for text in ["", " \t\n"] {
                let query = PlannerQuery::messages(text, 1);
                let mut ids = bridge
                    .search_inner(&query, canonical_candidates)
                    .unwrap()
                    .into_iter()
                    .map(|hit| hit.id)
                    .collect::<Vec<_>>();
                ids.sort_unstable();
                assert_eq!(ids, [1, 2], "blank text must retain facet-only browsing");
            }

            let query = PlannerQuery::messages("migration", 1);
            let ids = bridge
                .search_inner(&query, canonical_candidates)
                .unwrap()
                .into_iter()
                .map(|hit| hit.id)
                .collect::<Vec<_>>();
            assert_eq!(ids, [1], "ordinary text must still be searched");
        }
    }

    #[test]
    fn negative_queries_and_groups_keep_project_facets() {
        let bridge = setup_bridge_with_docs();
        let cases: &[(&str, &[i64])] = &[
            ("NOT migration", &[2]),
            ("-migration", &[2]),
            ("NOT migration AND NOT checklist", &[]),
            ("NOT migration NOT checklist", &[]),
            ("NOT subject:migration", &[2]),
            ("NOT body:plan", &[2]),
            ("NOT \"migration plan\"", &[2]),
            ("NOT id:1", &[2]),
            ("NOT nonexistent", &[1, 2]),
            ("deployment AND NOT migration", &[2]),
            ("NOT migration AND deployment", &[2]),
            ("(migrat*)", &[1]),
            ("subject:(deploy*)", &[2]),
            ("migration AND (review OR deployment)", &[1]),
            ("(migration OR deployment) AND checklist", &[2]),
        ];
        for canonical_candidates in [false, true] {
            for &(text, expected) in cases {
                let query = PlannerQuery::messages(text, 1);
                let mut ids = bridge
                    .search_inner(&query, canonical_candidates)
                    .unwrap()
                    .into_iter()
                    .map(|hit| hit.id)
                    .collect::<Vec<_>>();
                ids.sort_unstable();
                assert_eq!(
                    ids, expected,
                    "{text:?}, canonical_candidates={canonical_candidates}"
                );
            }
            for text in [
                "NOT migration OR NOT checklist",
                "NOT subject:\"\"",
                "NOT body:\"!!!\"",
                "NOT id:notanumber",
                "migration NOT unknown:field",
                "unknown:\"migration review",
                "migration NOT \"unterminated",
                "migration (review",
                "( )",
                "( * )",
                "(* OR *)",
                "(( * ))",
                "subject:\"\" AND NOT migration",
                "( AND OR )",
                "-migrat*",
            ] {
                let query = PlannerQuery::messages(text, 1);
                assert!(
                    bridge
                        .search_inner(&query, canonical_candidates)
                        .unwrap()
                        .is_empty(),
                    "refused query {text:?} must not become project-wide browsing"
                );
            }
        }
    }

    #[test]
    fn search_project_scoped() {
        let bridge = setup_bridge_with_docs();
        let query = PlannerQuery::messages("plan", 1);
        let results = bridge.search(&query);
        // "plan" appears in doc 1 (project 1), not doc 3 (project 2)
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, 1);
    }

    #[test]
    fn search_no_project_scope() {
        let bridge = setup_bridge_with_docs();
        let query = PlannerQuery {
            text: "search".to_string(),
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        // No project_id filter
        let results = bridge.search(&query);
        // "search" only appears in doc 2
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, 2);
    }

    #[test]
    fn search_with_sender_filter() {
        let bridge = setup_bridge_with_docs();
        let query = PlannerQuery {
            text: "plan fix".to_string(),
            doc_kind: DocKind::Message,
            direction: Some(Direction::Outbox),
            agent_name: Some("BlueLake".to_string()),
            ..Default::default()
        };
        // Should match docs from BlueLake only
        let results = bridge.search(&query);
        for r in &results {
            assert_eq!(r.from_agent.as_deref(), Some("BlueLake"));
        }
    }

    #[test]
    fn search_results_have_metadata() {
        let bridge = setup_bridge_with_docs();
        let query = PlannerQuery::messages("migration", 1);
        let results = bridge.search(&query);
        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert_eq!(r.doc_kind, DocKind::Message);
        assert_eq!(r.from_agent.as_deref(), Some("BlueLake"));
        assert_eq!(r.importance.as_deref(), Some("high"));
        assert_eq!(r.thread_id.as_deref(), Some("br-100"));
        assert!(r.created_ts.is_some());
        assert!(r.score.is_some());
    }

    #[test]
    fn search_no_results() {
        let bridge = setup_bridge_with_docs();
        let query = PlannerQuery::messages("nonexistent_xyzzy", 1);
        let results = bridge.search(&query);
        assert!(results.is_empty());
    }

    #[test]
    fn search_with_thread_filter() {
        let bridge = setup_bridge_with_docs();
        let query = PlannerQuery {
            text: "plan deploy fix".to_string(),
            doc_kind: DocKind::Message,
            thread_id: Some("br-100".to_string()),
            ..Default::default()
        };
        let results = bridge.search(&query);
        for r in &results {
            assert_eq!(r.thread_id.as_deref(), Some("br-100"));
        }
    }

    #[test]
    fn measure_index_dir_bytes_counts_nested_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nested = temp.path().join("nested");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        std::fs::write(temp.path().join("a.bin"), [1_u8; 4]).expect("write file a");
        std::fs::write(nested.join("b.bin"), [2_u8; 6]).expect("write file b");

        let size = measure_index_dir_bytes(temp.path());
        assert!(
            size >= 10,
            "expected at least 10 bytes, got {size} for {}",
            temp.path().display()
        );
    }

    // -- measure_index_dir_bytes edge cases --------------------------------

    #[test]
    fn measure_index_dir_bytes_nonexistent() {
        let size = measure_index_dir_bytes(Path::new("/tmp/nonexistent-dir-xyzzy-12345"));
        assert_eq!(size, 0);
    }

    #[test]
    fn measure_index_dir_bytes_empty_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let size = measure_index_dir_bytes(temp.path());
        assert_eq!(size, 0);
    }

    // -- build_search_filter tests -----------------------------------------

    #[test]
    fn filter_default_query_has_message_doc_kind() {
        let query = PlannerQuery::messages("test", 1);
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.doc_kind, Some(mcp_agent_mail_core::DocKind::Message));
        assert_eq!(filter.project_id, Some(1));
        assert!(filter.sender.is_none());
        assert!(filter.thread_id.is_none());
        assert!(filter.importance.is_none());
        assert!(filter.date_range.is_none());
    }

    #[test]
    fn filter_agent_doc_kind() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Agent,
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.doc_kind, Some(mcp_agent_mail_core::DocKind::Agent));
    }

    #[test]
    fn filter_project_doc_kind() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Project,
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.doc_kind, Some(mcp_agent_mail_core::DocKind::Project));
    }

    #[test]
    fn filter_thread_doc_kind_uses_mailbox_message_storage() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Thread,
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.doc_kind, Some(mcp_agent_mail_core::DocKind::Message));
    }

    #[test]
    fn filter_with_sender() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            direction: Some(Direction::Outbox),
            agent_name: Some("BlueLake".to_string()),
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.sender.as_deref(), Some("BlueLake"));
    }

    #[test]
    fn filter_with_agent_name_without_direction_requires_post_filter() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            agent_name: Some("BlueLake".to_string()),
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert!(filter.sender.is_none());
    }

    #[test]
    fn filter_with_agent_name_inbox_requires_post_filter() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            direction: Some(Direction::Inbox),
            agent_name: Some("BlueLake".to_string()),
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert!(filter.sender.is_none());
    }

    #[test]
    fn filter_with_thread_id() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            thread_id: Some("br-42".to_string()),
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.thread_id.as_deref(), Some("br-42"));
    }

    #[test]
    fn filter_importance_urgent_only() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::Urgent],
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.importance, Some(ImportanceFilter::Urgent));
    }

    #[test]
    fn filter_importance_high_only() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::High],
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.importance, Some(ImportanceFilter::High));
    }

    #[test]
    fn filter_importance_normal_only() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::Normal],
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.importance, Some(ImportanceFilter::Normal));
    }

    #[test]
    fn filter_importance_low_only() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::Low],
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert_eq!(filter.importance, Some(ImportanceFilter::Low));
    }

    #[test]
    fn filter_importance_high_and_urgent_combined() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::High, Importance::Urgent],
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        // High + Urgent without Normal/Low maps to ImportanceFilter::High.
        assert_eq!(filter.importance, Some(ImportanceFilter::High));
    }

    #[test]
    fn filter_importance_mixed_leaves_none() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::High, Importance::Low],
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        // Non-adjacent levels can't be expressed as a single filter → None.
        assert!(filter.importance.is_none());
    }

    #[test]
    fn filter_with_time_range() {
        use crate::search_planner::TimeRange;
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            time_range: TimeRange {
                min_ts: Some(1_000_000),
                max_ts: Some(2_000_000),
            },
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        let date_range = filter.date_range.expect("should have date_range");
        assert_eq!(date_range.start, Some(1_000_000));
        assert_eq!(date_range.end, Some(2_000_000));
    }

    #[test]
    fn filter_empty_time_range_no_date_filter() {
        use crate::search_planner::TimeRange;
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            time_range: TimeRange {
                min_ts: None,
                max_ts: None,
            },
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        assert!(filter.date_range.is_none());
    }

    #[test]
    fn importance_plan_high_only_requires_post_filter() {
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::High],
            ..Default::default()
        };
        let plan = build_importance_filter_plan(&query);
        assert_eq!(plan.filter, Some(ImportanceFilter::High));
        assert!(plan.needs_post_filter);
        assert_eq!(
            plan.exact_importances.expect("importance set"),
            BTreeSet::from(["high"])
        );
    }

    #[test]
    fn filter_half_open_time_range() {
        use crate::search_planner::TimeRange;
        let query = PlannerQuery {
            text: "test".to_string(),
            doc_kind: DocKind::Message,
            time_range: TimeRange {
                min_ts: Some(1_000_000),
                max_ts: None,
            },
            ..Default::default()
        };
        let filter = build_search_filter(&query, &build_importance_filter_plan(&query));
        let date_range = filter.date_range.expect("should have date_range");
        assert_eq!(date_range.start, Some(1_000_000));
        assert!(date_range.end.is_none());
    }

    // -- convert_results tests ---------------------------------------------

    fn make_search_results(hits: Vec<mcp_agent_mail_core::SearchHit>) -> SearchResults {
        use mcp_agent_mail_core::SearchMode;
        SearchResults {
            total_count: hits.len(),
            hits,
            mode_used: SearchMode::Lexical,
            explain: None,
            elapsed: std::time::Duration::ZERO,
        }
    }

    fn make_hit(
        doc_id: i64,
        score: f64,
        snippet: Option<&str>,
        metadata: std::collections::HashMap<String, serde_json::Value>,
    ) -> mcp_agent_mail_core::SearchHit {
        use mcp_agent_mail_core::DocKind as CoreDocKind;
        mcp_agent_mail_core::SearchHit {
            doc_id,
            doc_kind: CoreDocKind::Message,
            score,
            snippet: snippet.map(str::to_string),
            highlight_ranges: vec![],
            metadata,
        }
    }

    #[test]
    fn convert_empty_results() {
        let results = make_search_results(vec![]);
        let converted = convert_results(&results, DocKind::Message);
        assert!(converted.is_empty());
    }

    #[test]
    fn convert_results_preserves_doc_kind() {
        let mut meta = std::collections::HashMap::new();
        meta.insert("subject".to_string(), serde_json::json!("Test Subject"));
        meta.insert("sender".to_string(), serde_json::json!("RedPeak"));
        let hit = make_hit(42, 1.5, Some("snippet"), meta);
        let results = make_search_results(vec![hit]);

        for kind in &[
            DocKind::Message,
            DocKind::Agent,
            DocKind::Project,
            DocKind::Thread,
        ] {
            let converted = convert_results(&results, *kind);
            assert_eq!(converted.len(), 1);
            assert_eq!(converted[0].doc_kind, *kind);
        }
    }

    #[test]
    fn convert_results_extracts_all_metadata_fields() {
        let mut meta = std::collections::HashMap::new();
        meta.insert("subject".to_string(), serde_json::json!("Important Mail"));
        meta.insert("sender".to_string(), serde_json::json!("GoldHawk"));
        meta.insert("importance".to_string(), serde_json::json!("urgent"));
        meta.insert("thread_id".to_string(), serde_json::json!("br-500"));
        meta.insert(
            "created_ts".to_string(),
            serde_json::json!(9_876_543_210i64),
        );
        meta.insert("project_id".to_string(), serde_json::json!(3i64));
        let hit = make_hit(99, 2.5, Some("snippet text"), meta);
        let results = make_search_results(vec![hit]);
        let converted = convert_results(&results, DocKind::Message);
        let r = &converted[0];

        assert_eq!(r.id, 99);
        assert_eq!(r.score, Some(2.5));
        assert_eq!(r.title, "Important Mail");
        assert_eq!(r.body, "snippet text");
        assert_eq!(r.from_agent.as_deref(), Some("GoldHawk"));
        assert_eq!(r.importance.as_deref(), Some("urgent"));
        assert_eq!(r.thread_id.as_deref(), Some("br-500"));
        assert_eq!(r.created_ts, Some(9_876_543_210));
        assert_eq!(r.project_id, Some(3));
        assert!(!r.redacted);
        assert!(r.redaction_reason.is_none());
        assert!(r.ack_required.is_none());
    }

    #[test]
    fn convert_results_handles_missing_metadata() {
        let hit = make_hit(1, 0.5, None, std::collections::HashMap::new());
        let results = make_search_results(vec![hit]);
        let converted = convert_results(&results, DocKind::Message);
        let r = &converted[0];

        assert_eq!(r.id, 1);
        assert_eq!(r.title, "");
        assert_eq!(r.body, "");
        assert_eq!(r.from_agent.as_deref(), Some(UNKNOWN_SENDER_DISPLAY));
        assert!(r.importance.is_none());
        assert!(r.thread_id.is_none());
        assert!(r.created_ts.is_none());
        assert!(r.project_id.is_none());
    }

    #[test]
    fn convert_results_replaces_empty_sender_with_unknown_placeholder() {
        let mut meta = std::collections::HashMap::new();
        meta.insert("subject".to_string(), serde_json::json!("Subject"));
        meta.insert("sender".to_string(), serde_json::json!(""));
        let hit = make_hit(7, 0.8, Some("snippet"), meta);
        let results = make_search_results(vec![hit]);
        let converted = convert_results(&results, DocKind::Message);

        assert_eq!(converted.len(), 1);
        assert_eq!(
            converted[0].from_agent.as_deref(),
            Some(UNKNOWN_SENDER_DISPLAY)
        );
    }

    // -- TantivyBridge in_memory and accessors ------------------------------

    #[test]
    fn in_memory_bridge_has_empty_index_dir() {
        let bridge = TantivyBridge::in_memory();
        assert_eq!(bridge.index_dir(), Path::new(""));
    }

    #[test]
    fn in_memory_bridge_provides_index_and_handles() {
        let bridge = TantivyBridge::in_memory();
        // Should be able to get a reader (empty index is valid).
        let reader = bridge.index().reader().expect("reader");
        assert_eq!(reader.searcher().num_docs(), 0);
        // handles should have non-zero field references.
        let _subject = bridge.handles().subject;
        let _body = bridge.handles().body;
    }

    // -- TantivyBridge::open with temp directory ----------------------------

    #[test]
    fn open_creates_new_index_in_empty_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = TantivyBridge::open(temp.path()).expect("open bridge");
        assert_eq!(bridge.index_dir(), temp.path());

        // meta.json should exist after index creation.
        assert!(temp.path().join("meta.json").exists());

        // Empty index should have 0 docs.
        let reader = bridge.index().reader().expect("reader");
        assert_eq!(reader.searcher().num_docs(), 0);
    }

    #[test]
    fn open_reuses_existing_index() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Create an index and add a doc.
        let bridge1 = TantivyBridge::open(temp.path()).expect("open1");
        let handles = bridge1.handles();
        let mut writer = bridge1.index().writer(15_000_000).expect("writer");
        writer
            .add_document(doc!(
                handles.id => 42u64,
                handles.doc_kind => "message",
                handles.subject => "Reopen test",
                handles.body => "Body content",
                handles.sender => "TestAgent",
                handles.project_slug => "proj",
                handles.project_id => 1u64,
                handles.thread_id => "t-1",
                handles.importance => "normal",
                handles.created_ts => 1_000_000i64
            ))
            .expect("add doc");
        writer.commit().expect("commit");
        drop(bridge1);

        // Reopen the same directory — should find the existing doc.
        let bridge2 = TantivyBridge::open(temp.path()).expect("open2");
        let reader = bridge2.index().reader().expect("reader");
        assert_eq!(reader.searcher().num_docs(), 1);
    }

    #[test]
    fn open_creates_missing_parent_dirs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nested = temp.path().join("a").join("b").join("c");
        let bridge = TantivyBridge::open(&nested).expect("open nested");
        assert!(nested.join("meta.json").exists());
        assert_eq!(bridge.index_dir(), nested.as_path());
    }

    #[test]
    fn init_bridge_rejects_different_index_dir_after_first_init() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let temp_a = tempfile::tempdir().expect("tempdir a");
        let temp_b = tempfile::tempdir().expect("tempdir b");

        init_bridge(temp_a.path()).expect("init first bridge");
        init_bridge(temp_a.path()).expect("reinit same path");
        let err = init_bridge(temp_b.path()).expect_err("reject different bridge path");

        assert!(err.contains("already initialized"));
        assert_eq!(
            get_bridge()
                .expect("bridge should stay initialized")
                .index_dir(),
            temp_a.path()
        );
        reset_bridge_for_tests();
    }

    #[test]
    fn init_or_switch_bridge_replaces_different_index_dir() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let temp_a = tempfile::tempdir().expect("tempdir a");
        let temp_b = tempfile::tempdir().expect("tempdir b");

        init_bridge(temp_a.path()).expect("init first bridge");
        init_or_switch_bridge(temp_b.path()).expect("switch bridge path");

        assert_eq!(
            get_bridge()
                .expect("bridge should stay initialized")
                .index_dir(),
            temp_b.path()
        );
        reset_bridge_for_tests();
    }

    // -- Search with multiple hits -----------------------------------------

    #[test]
    fn search_returns_hits_with_scores() {
        let bridge = setup_bridge_with_docs();
        // "plan" appears in doc 1 subject ("Migration plan review") and body.
        let query = PlannerQuery::messages("plan", 1);
        let results = bridge.search(&query);
        assert!(!results.is_empty(), "should find at least one result");
        for r in &results {
            assert!(r.score.is_some(), "every result should have a score");
            assert!(
                r.score.unwrap() > 0.0,
                "score should be positive, got {:?}",
                r.score
            );
        }
    }

    #[test]
    fn search_cursor_exhausts_scoped_date_filtered_corpus() {
        use crate::search_planner::TimeRange;

        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();
        let mut writer = bridge
            .index()
            .writer_with_num_threads(1, 15_000_000)
            .unwrap();
        for id in (1..=120_u64).rev() {
            writer
                .add_document(doc!(
                    handles.id => id,
                    handles.doc_kind => "message",
                    handles.project_id => 1_u64,
                    handles.subject => "paginated matching text",
                    handles.body => "paginated matching text",
                    handles.created_ts => i64::try_from(id).unwrap()
                ))
                .unwrap();
        }
        // A duplicate numeric identity from another kind/project must neither
        // enter the page nor replace its matching boundary during score refresh.
        writer
            .add_document(doc!(
                handles.id => 7_u64,
                handles.doc_kind => "agent",
                handles.project_id => 2_u64,
                handles.subject => "paginated matching text",
                handles.body => "paginated matching text",
                handles.created_ts => 7_i64
            ))
            .unwrap();
        writer.commit().unwrap();

        let mut query = PlannerQuery::messages("paginated", 1);
        query.time_range = TimeRange {
            min_ts: Some(5),
            max_ts: Some(110),
        };
        query.limit = Some(3);
        let mut ids = Vec::new();
        for _ in 0..=120 {
            let page = bridge.search(&query);
            assert!(page.len() <= 3);
            assert!(page.iter().all(|hit| hit.project_id == Some(1)));
            ids.extend(page.iter().map(|hit| hit.id));
            let Some(last) = page.last() else { break };
            query.cursor = Some(
                SearchCursor {
                    score: last.score.unwrap(),
                    id: last.id,
                }
                .encode(),
            );
        }
        assert_eq!(ids, (5..=110).collect::<Vec<_>>());
    }

    // -- Incremental indexing tests ----------------------------------------

    fn make_indexable(id: i64, subject: &str, body: &str) -> IndexableMessage {
        IndexableMessage {
            id,
            project_id: 1,
            project_slug: "test-project".to_string(),
            sender_name: "TestAgent".to_string(),
            subject: subject.to_string(),
            body_md: body.to_string(),
            thread_id: Some("thread-1".to_string()),
            importance: "normal".to_string(),
            created_ts: 1_000_000_000_000,
        }
    }

    #[test]
    fn busy_writer_fails_fast_only_under_the_fail_fast_policy() {
        // br-kp1in.18: the CLI's live refresh used to sleep through five
        // backoffs (1.55 s) for a writer the running server never releases.
        let dir = tempfile::tempdir().expect("index dir");
        let holder = TantivyBridge::open_scoped(dir.path(), false).expect("holder index");
        let contender = TantivyBridge::open_scoped(dir.path(), false).expect("contender index");
        let held = acquire_writer_with_retry(holder.index(), WriterBusyPolicy::Retry, None)
            .expect("holder takes the writer");

        let started = std::time::Instant::now();
        let Err(error) =
            acquire_writer_with_retry(contender.index(), WriterBusyPolicy::FailFast, None)
        else {
            panic!("the writer is held, fail-fast must not acquire it");
        };
        assert!(is_writer_held_elsewhere(&error), "{error}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "fail-fast must not back off: {:?}",
            started.elapsed()
        );

        let started = std::time::Instant::now();
        let Err(error) =
            acquire_writer_with_retry(contender.index(), WriterBusyPolicy::Retry, None)
        else {
            panic!("the writer is still held, retry must not acquire it");
        };
        assert!(is_writer_held_elsewhere(&error), "{error}");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(1_500),
            "the retry policy keeps its backoff for short-lived holders: {:?}",
            started.elapsed()
        );

        drop(held);
        acquire_writer_with_retry(contender.index(), WriterBusyPolicy::FailFast, None)
            .expect("a released writer is acquired under fail-fast too");
    }

    #[test]
    fn with_tantivy_writer_retains_writer_across_calls() {
        // GH#239: sequential writes must reuse one retained writer instead of
        // opening (and spawning merge workers for) a fresh writer per call.
        let bridge = TantivyBridge::in_memory();
        assert!(bridge.writer.lock().unwrap().is_none());

        let handles = bridge.handles();
        for id in [301_i64, 302_i64] {
            let msg = make_indexable(id, "Retained writer", "Body");
            with_tantivy_writer_policy(&bridge, WriterBusyPolicy::Retry, None, |writer| {
                upsert_indexable_message(writer, handles, &msg)?;
                writer
                    .commit()
                    .map_err(|e| format!("Tantivy commit error: {e}"))?;
                Ok(())
            })
            .expect("indexed via retained writer");
            assert!(
                bridge.writer.lock().unwrap().is_some(),
                "writer must stay retained after a successful write"
            );
        }

        let results = bridge.search(&PlannerQuery {
            text: "Retained".to_string(),
            doc_kind: DocKind::Message,
            project_id: Some(1),
            ..Default::default()
        });
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn with_tantivy_writer_drops_writer_on_operation_error() {
        // A failed closure may leave uncommitted operations on the retained
        // writer; the writer must be dropped so they cannot leak into a later
        // caller's commit.
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let stale = make_indexable(401, "Uncommitted casualty", "Body");
        let err = with_tantivy_writer_policy(&bridge, WriterBusyPolicy::Retry, None, |writer| {
            upsert_indexable_message(writer, handles, &stale)?;
            Err::<(), String>("simulated failure after staging a doc".to_string())
        });
        assert!(err.is_err());
        assert!(
            bridge.writer.lock().unwrap().is_none(),
            "failed write must drop the retained writer"
        );

        let msg = make_indexable(402, "Fresh start", "Body");
        with_tantivy_writer_policy(&bridge, WriterBusyPolicy::Retry, None, |writer| {
            upsert_indexable_message(writer, handles, &msg)?;
            writer
                .commit()
                .map_err(|e| format!("Tantivy commit error: {e}"))?;
            Ok(())
        })
        .expect("write after recovery");

        let stale_results = bridge.search(&PlannerQuery {
            text: "casualty".to_string(),
            doc_kind: DocKind::Message,
            project_id: Some(1),
            ..Default::default()
        });
        assert!(
            stale_results.is_empty(),
            "uncommitted doc from the failed write must not survive"
        );
        let fresh_results = bridge.search(&PlannerQuery {
            text: "Fresh".to_string(),
            doc_kind: DocKind::Message,
            project_id: Some(1),
            ..Default::default()
        });
        assert_eq!(fresh_results.len(), 1);
    }

    #[test]
    fn indexable_message_fields_roundtrip() {
        // Verify IndexableMessage can be created and all fields accessed.
        let msg = IndexableMessage {
            id: 42,
            project_id: 7,
            project_slug: "backend".to_string(),
            sender_name: "BlueLake".to_string(),
            subject: "Test Subject".to_string(),
            body_md: "Test body content".to_string(),
            thread_id: Some("br-100".to_string()),
            importance: "high".to_string(),
            created_ts: 1_234_567_890,
        };
        assert_eq!(msg.id, 42);
        assert_eq!(msg.project_id, 7);
        assert_eq!(msg.project_slug, "backend");
        assert_eq!(msg.sender_name, "BlueLake");
        assert_eq!(msg.thread_id.as_deref(), Some("br-100"));
    }

    #[test]
    fn index_message_via_bridge_directly() {
        // Test the indexing logic by manually creating a bridge and indexing.
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let msg = make_indexable(
            100,
            "Indexing test subject",
            "Body about database migration",
        );

        #[allow(clippy::cast_sign_loss)]
        let id_u64 = msg.id as u64;
        #[allow(clippy::cast_sign_loss)]
        let project_id_u64 = msg.project_id as u64;

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        writer
            .add_document(doc!(
                handles.id => id_u64,
                handles.doc_kind => "message",
                handles.subject => msg.subject.as_str(),
                handles.body => msg.body_md.as_str(),
                handles.sender => msg.sender_name.as_str(),
                handles.project_slug => msg.project_slug.as_str(),
                handles.project_id => project_id_u64,
                handles.thread_id => msg.thread_id.as_deref().unwrap_or(""),
                handles.importance => msg.importance.as_str(),
                handles.created_ts => msg.created_ts
            ))
            .unwrap();
        writer.commit().unwrap();

        // Search for the indexed message.
        let query = PlannerQuery {
            text: "database migration".to_string(),
            doc_kind: DocKind::Message,
            project_id: Some(1),
            ..Default::default()
        };
        let results = bridge.search(&query);
        assert_eq!(results.len(), 1, "should find the indexed message");
        assert_eq!(results[0].id, 100);
        assert_eq!(results[0].from_agent.as_deref(), Some("TestAgent"));
    }

    #[test]
    fn index_batch_via_bridge_directly() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let messages = vec![
            make_indexable(1, "First message", "Content about Rust programming"),
            make_indexable(2, "Second message", "Content about Python scripting"),
            make_indexable(3, "Third message", "Content about database optimization"),
        ];

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        for msg in &messages {
            #[allow(clippy::cast_sign_loss)]
            let id_u64 = msg.id as u64;
            #[allow(clippy::cast_sign_loss)]
            let project_id_u64 = msg.project_id as u64;
            writer
                .add_document(doc!(
                    handles.id => id_u64,
                    handles.doc_kind => "message",
                    handles.subject => msg.subject.as_str(),
                    handles.body => msg.body_md.as_str(),
                    handles.sender => msg.sender_name.as_str(),
                    handles.project_slug => msg.project_slug.as_str(),
                    handles.project_id => project_id_u64,
                    handles.thread_id => msg.thread_id.as_deref().unwrap_or(""),
                    handles.importance => msg.importance.as_str(),
                    handles.created_ts => msg.created_ts
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        let reader = bridge.index().reader().unwrap();
        assert_eq!(reader.searcher().num_docs(), 3);

        // Search for "Rust" — should find only first message.
        let query = PlannerQuery {
            text: "Rust programming".to_string(),
            doc_kind: DocKind::Message,
            project_id: Some(1),
            ..Default::default()
        };
        let results = bridge.search(&query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, 1);
    }

    #[test]
    fn search_with_empty_text_and_project_filter_returns_filtered_results() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let project_one = make_indexable(1, "Alpha subject", "first body");
        let mut project_two = make_indexable(2, "Beta subject", "second body");
        project_two.project_id = 2;
        project_two.project_slug = "other-project".to_string();
        project_two.thread_id = Some("thread-2".to_string());

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        for msg in [&project_one, &project_two] {
            #[allow(clippy::cast_sign_loss)]
            let id_u64 = msg.id as u64;
            #[allow(clippy::cast_sign_loss)]
            let project_id_u64 = msg.project_id as u64;
            writer
                .add_document(doc!(
                    handles.id => id_u64,
                    handles.doc_kind => "message",
                    handles.subject => msg.subject.as_str(),
                    handles.body => msg.body_md.as_str(),
                    handles.sender => msg.sender_name.as_str(),
                    handles.project_slug => msg.project_slug.as_str(),
                    handles.project_id => project_id_u64,
                    handles.thread_id => msg.thread_id.as_deref().unwrap_or(""),
                    handles.importance => msg.importance.as_str(),
                    handles.created_ts => msg.created_ts
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        let query = PlannerQuery {
            text: String::new(),
            doc_kind: DocKind::Message,
            project_id: Some(2),
            ..Default::default()
        };
        let results = bridge.search(&query);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, 2);
        assert_eq!(results[0].project_id, Some(2));
    }

    #[test]
    fn upsert_indexable_message_replaces_previous_document_by_id() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();
        let mut writer = bridge.index().writer(15_000_000).unwrap();

        let first = make_indexable(99, "Legacy subject", "legacy token alpha");
        let second = make_indexable(99, "Canonical subject", "canonical token beta");

        upsert_indexable_message(&writer, handles, &first).unwrap();
        upsert_indexable_message(&writer, handles, &second).unwrap();
        writer.commit().unwrap();

        let reader = bridge.index().reader().unwrap();
        assert_eq!(
            reader.searcher().num_docs(),
            1,
            "upsert must leave exactly one live document per id"
        );

        let beta_query = PlannerQuery {
            text: "canonical token".to_string(),
            doc_kind: DocKind::Message,
            project_id: Some(1),
            ..Default::default()
        };
        let beta_results = bridge.search(&beta_query);
        assert_eq!(beta_results.len(), 1);
        assert_eq!(beta_results[0].id, 99);
        assert_eq!(beta_results[0].title, "Canonical subject");

        let legacy_query = PlannerQuery {
            text: "legacy token".to_string(),
            doc_kind: DocKind::Message,
            project_id: Some(1),
            ..Default::default()
        };
        let legacy_results = bridge.search(&legacy_query);
        assert!(
            legacy_results.is_empty(),
            "legacy document should be replaced"
        );
    }

    #[test]
    fn upsert_indexable_message_rejects_negative_id() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();
        let writer = bridge.index().writer(15_000_000).unwrap();

        let mut invalid = make_indexable(1, "x", "y");
        invalid.id = -1;

        let result = upsert_indexable_message(&writer, handles, &invalid);
        assert!(result.is_err());
    }

    #[test]
    fn indexable_message_no_thread_id() {
        let msg = IndexableMessage {
            id: 1,
            project_id: 1,
            project_slug: "proj".to_string(),
            sender_name: "Agent".to_string(),
            subject: "No thread".to_string(),
            body_md: "Body".to_string(),
            thread_id: None,
            importance: "low".to_string(),
            created_ts: 0,
        };
        assert!(msg.thread_id.is_none());

        // Index with None thread_id — should use empty string.
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();
        let mut writer = bridge.index().writer(15_000_000).unwrap();
        writer
            .add_document(doc!(
                handles.id => 1u64,
                handles.doc_kind => "message",
                handles.subject => msg.subject.as_str(),
                handles.body => msg.body_md.as_str(),
                handles.sender => msg.sender_name.as_str(),
                handles.project_slug => msg.project_slug.as_str(),
                handles.project_id => 1u64,
                handles.thread_id => msg.thread_id.as_deref().unwrap_or(""),
                handles.importance => msg.importance.as_str(),
                handles.created_ts => msg.created_ts
            ))
            .unwrap();
        writer.commit().unwrap();

        let reader = bridge.index().reader().unwrap();
        assert_eq!(reader.searcher().num_docs(), 1);
    }

    #[test]
    fn indexable_message_clone_and_debug() {
        let msg = make_indexable(1, "Test", "Body");
        let cloned = msg.clone();
        assert_eq!(cloned.id, msg.id);
        assert_eq!(cloned.subject, msg.subject);
        let debug = format!("{msg:?}");
        assert!(debug.contains("IndexableMessage"));
    }

    // ── Backfill tests ──────────────────────────────────────────────────────

    /// Helper: create a temp `SQLite` DB with the minimal schema needed for
    /// `backfill_from_db` (projects, agents, messages tables).
    fn create_test_db(dir: &std::path::Path, messages: &[(i64, &str, &str, &str, &str)]) -> String {
        let db_path = dir.join("test.sqlite3");
        let path_str = db_path.to_str().unwrap();
        let conn = DbConn::open_file(path_str).unwrap();

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL, \
             human_key TEXT NOT NULL, created_at INTEGER NOT NULL)",
            &[],
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'test-proj', 'test', 0)",
            &[],
        )
        .unwrap();
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, \
             name TEXT NOT NULL, program TEXT NOT NULL DEFAULT '', \
             model TEXT NOT NULL DEFAULT '', task_description TEXT NOT NULL DEFAULT '', \
             inception_ts INTEGER NOT NULL DEFAULT 0, last_active_ts INTEGER NOT NULL DEFAULT 0, \
             attachments_policy TEXT NOT NULL DEFAULT 'auto', contact_policy TEXT NOT NULL DEFAULT 'auto')",
            &[],
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name) VALUES (1, 1, 'BlueLake')",
            &[],
        )
        .unwrap();
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT, \
             project_id INTEGER NOT NULL, sender_id INTEGER NOT NULL, \
             thread_id TEXT, subject TEXT NOT NULL, body_md TEXT NOT NULL, \
             importance TEXT NOT NULL DEFAULT 'normal', ack_required INTEGER NOT NULL DEFAULT 0, \
             created_ts INTEGER NOT NULL, attachments TEXT NOT NULL DEFAULT '[]')",
            &[],
        )
        .unwrap();

        for (id, subject, body, importance, thread_id) in messages {
            use sqlmodel_core::Value;
            conn.execute_sync(
                "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, created_ts) \
                 VALUES (?, 1, 1, ?, ?, ?, ?, 1000000)",
                &[
                    Value::BigInt(*id),
                    Value::Text(thread_id.to_string()),
                    Value::Text(subject.to_string()),
                    Value::Text(body.to_string()),
                    Value::Text(importance.to_string()),
                ],
            )
            .unwrap();
        }

        path_str.to_string()
    }

    #[test]
    fn backfill_from_db_empty_database() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(tmp.path(), &[]);

        // backfill_from_db requires the global bridge to be set.
        // Without the bridge, it returns (0, 0) immediately.
        let result = backfill_from_db(&db_path);
        assert!(result.is_ok());
        let (indexed, _skipped) = result.unwrap();
        assert_eq!(indexed, 0, "empty DB should index 0 messages");
    }

    #[test]
    fn cancelled_startup_backfill_preserves_committed_index_and_retries() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "preservedmail", "committed body", "normal", "thread")],
        );
        let conn =
            crate::guard_db_conn(DbConn::open_file(&path).unwrap(), "cancel backfill fixture");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (2, 'other-proj', 'other', 0)",
            &[],
        ).unwrap();
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name) VALUES (2, 2, 'RedFox')",
            &[],
        )
        .unwrap();
        for migration in crate::schema::schema_migrations()
            .into_iter()
            .filter(|migration| migration.id.starts_with("v29_"))
        {
            conn.execute_sync(&migration.up, &[]).unwrap();
        }
        init_bridge(index.path()).unwrap();
        assert_eq!(backfill_from_db(&path).unwrap(), (1, 0));
        let bridge = get_bridge().unwrap();
        let marker_before = std::fs::read(backfill_state_path(&bridge)).unwrap();
        let index_before = std::fs::read(index.path().join("meta.json")).unwrap();

        conn.execute_sync("BEGIN", &[]).unwrap();
        for id in 2..=502 {
            let project = if id == 502 { 2 } else { 1 };
            conn.execute_sync(
                "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                 VALUES (?, ?, ?, ?, 'retained source body', 2000000)",
                &[
                    Value::BigInt(id),
                    Value::BigInt(project),
                    Value::BigInt(project),
                    Value::Text(
                        if project == 2 {
                            "othermailbox"
                        } else {
                            "resumablemail"
                        }
                        .into(),
                    ),
                ],
            )
            .unwrap();
        }
        conn.execute_sync("COMMIT", &[]).unwrap();
        drop(conn);

        let cancelled = Arc::new(AtomicBool::new(false));
        let scanned = Arc::new(AtomicU64::new(0));
        BACKFILL_SCAN_OBSERVER.with(|observer| {
            let cancelled = Arc::clone(&cancelled);
            let scanned = Arc::clone(&scanned);
            *observer.borrow_mut() = Some(Box::new(move |indexed| {
                scanned.store(u64::try_from(indexed).unwrap(), Ordering::Release);
                cancelled.store(true, Ordering::Release);
            }));
        });
        let interrupted = backfill_from_db_cancellable(&path, &cancelled);
        BACKFILL_SCAN_OBSERVER.with(|observer| {
            observer.borrow_mut().take();
        });
        assert_eq!(
            scanned.load(Ordering::Acquire),
            500,
            "cancel after an actual full scan page"
        );
        assert_eq!(interrupted.unwrap_err(), BACKFILL_CANCELLED);
        assert_eq!(
            std::fs::read(backfill_state_path(&bridge)).unwrap(),
            marker_before
        );
        assert_eq!(
            std::fs::read(index.path().join("meta.json")).unwrap(),
            index_before
        );
        assert!(
            bridge
                .search(&PlannerQuery::messages("resumablemail", 1))
                .is_empty()
        );
        assert_eq!(
            bridge.search(&PlannerQuery::messages("preservedmail", 1))[0].id,
            1
        );
        drop(bridge);

        // Reopen the actual on-disk index as a later server would. The stopped
        // scan may not leave a false watermark or retained uncommitted deletes.
        reset_bridge_for_tests();
        init_bridge(index.path()).unwrap();
        let resumed = backfill_from_db_cancellable(&path, &AtomicBool::new(false)).unwrap();
        assert_eq!(resumed, (501, 0));
        let bridge = get_bridge().unwrap();
        assert_eq!(bridge.index().reader().unwrap().searcher().num_docs(), 502);
        assert!(
            bridge
                .search(&PlannerQuery::messages("othermailbox", 1))
                .is_empty()
        );
        assert_eq!(
            bridge.search(&PlannerQuery::messages("othermailbox", 2))[0].id,
            502
        );
        assert_eq!(
            bridge.search(&PlannerQuery::messages("preservedmail", 1))[0].id,
            1
        );
        reset_bridge_for_tests();
    }

    #[test]
    fn cancelled_startup_backfill_leaves_contended_local_locks() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "preservedmail", "body", "normal", "thread")],
        );
        init_bridge(index.path()).unwrap();
        let bridge = get_bridge().unwrap();

        for hold_source in [true, false] {
            let source_lock = hold_source.then(|| bridge.source_operation.lock().unwrap());
            let writer_lock = (!hold_source).then(|| bridge.writer.lock().unwrap());
            let cancelled = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancelled);
            let worker_path = path.clone();
            let (parked_tx, parked_rx) = std::sync::mpsc::channel();
            let (finished_tx, finished_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                BACKFILL_LOCK_WAIT_OBSERVER.with(|observer| {
                    *observer.borrow_mut() = Some(Box::new(move |lock| {
                        let _ = parked_tx.send(lock);
                    }));
                });
                let result = backfill_from_db_cancellable(&worker_path, &worker_cancel);
                finished_tx.send(result).unwrap();
            });
            let parked = parked_rx.recv_timeout(std::time::Duration::from_secs(5));
            cancelled.store(true, Ordering::Release);
            let result = finished_rx.recv_timeout(std::time::Duration::from_secs(1));
            // Always release before joining/asserting so the old blocking
            // implementation fails the assertion instead of hanging the test.
            drop(source_lock);
            drop(writer_lock);
            worker.join().unwrap();
            assert_eq!(
                parked.expect("backfill must enter the real contended mutex wait"),
                if hold_source { "source" } else { "writer" }
            );
            assert_eq!(
                result
                    .expect("cancelled backfill must not wait for the held lock")
                    .unwrap_err(),
                BACKFILL_CANCELLED
            );
        }
        assert!(!backfill_state_path(&bridge).exists());
        reset_bridge_for_tests();
    }

    #[test]
    fn cancelled_startup_backfill_stops_native_busy_retries() {
        let source = tempfile::tempdir().unwrap();
        let path = create_test_db(source.path(), &[]);
        let owner = crate::guard_db_conn(DbConn::open_file(&path).unwrap(), "busy retry owner");
        let contender =
            crate::guard_db_conn(DbConn::open_file(&path).unwrap(), "busy retry contender");
        owner
            .execute_raw("PRAGMA autocommit_retain = OFF; PRAGMA busy_timeout = 0;")
            .unwrap();
        contender
            .execute_raw("PRAGMA autocommit_retain = OFF; PRAGMA busy_timeout = 0;")
            .unwrap();
        owner.execute_sync("BEGIN IMMEDIATE", &[]).unwrap();
        let cancelled = AtomicBool::new(false);
        let mut attempts = 0;
        let mut observed_busy = false;
        let result =
            with_bootstrap_lock_retry("native startup retry control", Some(&cancelled), || {
                attempts += 1;
                if attempts > 1 {
                    // A broken retry loop must finish and fail the count assertion
                    // rather than consume the entire bootstrap retry budget.
                    owner.execute_sync("ROLLBACK", &[]).unwrap();
                }
                let result = contender.execute_sync("BEGIN IMMEDIATE", &[]);
                if let Err(error) = &result {
                    observed_busy = crate::error::is_lock_error(&error.to_string());
                    cancelled.store(true, Ordering::Release);
                }
                result
            });
        let _ = owner.execute_sync("ROLLBACK", &[]);
        let _ = contender.execute_sync("ROLLBACK", &[]);
        assert!(
            observed_busy,
            "control must encounter an actual native writer lock"
        );
        assert_eq!(
            attempts, 1,
            "shutdown must not issue another native operation"
        );
        assert_eq!(result.unwrap_err(), BACKFILL_CANCELLED);
        contender.execute_sync("BEGIN IMMEDIATE", &[]).unwrap();
        contender.execute_sync("ROLLBACK", &[]).unwrap();
    }

    #[test]
    fn backfill_from_db_nonexistent_file_returns_error() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source = tempfile::tempdir().unwrap();
        let index_dir = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "preservedmail", "body", "normal", "thread")],
        );
        init_bridge(index_dir.path()).unwrap();
        backfill_from_db(&path).unwrap();
        let bridge = get_bridge().unwrap();
        let marker = std::fs::read(backfill_state_path(&bridge)).unwrap();
        let meta = std::fs::read(index_dir.path().join("meta.json")).unwrap();
        let missing = source.path().join("missing.sqlite3");
        let error = backfill_from_db(missing.to_str().unwrap()).unwrap_err();
        assert!(error.contains("cannot open DB"), "{error}");
        assert!(
            !missing.exists(),
            "read-side backfill cannot create its source"
        );

        let uninitialized = source.path().join("uninitialized.sqlite3");
        let conn = DbConn::open_file(uninitialized.to_str().unwrap()).unwrap();
        conn.execute_sync("CREATE TABLE unrelated (id INTEGER)", &[])
            .unwrap();
        crate::close_db_conn(conn, "source without mailbox schema");
        let error = backfill_from_db(uninitialized.to_str().unwrap()).unwrap_err();
        assert!(error.contains("no messages table"), "{error}");
        assert_eq!(std::fs::read(backfill_state_path(&bridge)).unwrap(), marker);
        assert_eq!(
            std::fs::read(index_dir.path().join("meta.json")).unwrap(),
            meta
        );
        assert_eq!(fetch_index_message_stats(&bridge).unwrap().count, 1);
        assert_eq!(backfill_from_db(&path).unwrap(), (1, 0));
        reset_bridge_for_tests();
    }

    #[test]
    fn backfill_from_db_with_sqlite_url_prefix() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(tmp.path(), &[]);

        // Test with sqlite:// prefix — backfill should strip it.
        let url = format!("sqlite://{db_path}");
        let result = backfill_from_db(&url);
        assert!(result.is_ok());
    }

    #[test]
    fn backfill_from_db_with_sqlite_triple_slash_prefix() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(tmp.path(), &[]);

        // Test with sqlite:/// prefix.
        let url = format!("sqlite:///{db_path}");
        let result = backfill_from_db(&url);
        assert!(result.is_ok());
    }

    #[test]
    fn backfill_from_db_keeps_orphaned_sender_placeholder() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();

        let tmp = tempfile::TempDir::new().unwrap();
        let index_dir = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(
            tmp.path(),
            &[(
                1,
                "Orphan subject",
                "orphan body",
                "normal",
                "thread-orphan",
            )],
        );
        let conn = DbConn::open_file(&db_path).expect("open backfill db");
        conn.execute_sync("DELETE FROM agents WHERE id = 1", &[])
            .expect("delete sender row");

        init_bridge(index_dir.path()).expect("init bridge");
        let (indexed, _) = backfill_from_db(&db_path).expect("backfill from db");
        assert_eq!(indexed, 1);

        let results = get_bridge()
            .expect("bridge initialized")
            .search(&PlannerQuery {
                text: "Orphan".to_string(),
                doc_kind: DocKind::Message,
                project_id: Some(1),
                ..Default::default()
            });
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].from_agent.as_deref(),
            Some(UNKNOWN_SENDER_DISPLAY)
        );

        reset_bridge_for_tests();
    }

    #[test]
    fn backfill_refreshes_lower_id_content_changes() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let tmp = tempfile::TempDir::new().unwrap();
        let index_dir = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(
            tmp.path(),
            &[
                (1, "amberstart", "copperstart", "normal", "thread-one"),
                (2, "unchanged", "tail message", "normal", "thread-two"),
            ],
        );
        init_bridge(index_dir.path()).expect("initialize real Tantivy index");
        assert_eq!(backfill_from_db(&db_path).expect("initial backfill").0, 2);
        let bridge = get_bridge().expect("initialized bridge");
        let search = |text: &str| {
            bridge.search(&PlannerQuery {
                text: text.to_string(),
                doc_kind: DocKind::Message,
                project_id: Some(1),
                ..Default::default()
            })
        };
        assert_eq!(search("amberstart").len(), 1);
        let conn = DbConn::open_file(&db_path).expect("open real runtime writer");
        let before = fetch_db_message_watermark(&conn, None).expect("initial watermark");
        conn.execute_sync(
            "UPDATE messages SET subject = 'violetfinish', body_md = 'silverfinish' WHERE id = 1",
            &[],
        )
        .expect("change lower-ID subject and body");
        assert_eq!(fetch_db_message_watermark(&conn, None).unwrap(), before);
        backfill_from_db(&db_path).expect("refresh after committed edit");
        assert_eq!(
            search("violetfinish").len(),
            1,
            "new subject must be searchable"
        );
        assert_eq!(
            search("silverfinish").len(),
            1,
            "new body must be searchable"
        );
        assert!(
            search("amberstart").is_empty(),
            "old subject must disappear"
        );
        assert!(search("copperstart").is_empty(), "old body must disappear");
        assert_eq!(search("unchanged").len(), 1, "tail document survives");
        reset_bridge_for_tests();
    }

    #[test]
    fn backfill_clock_preserves_append_progress_and_refreshes_deletions() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let tmp = tempfile::TempDir::new().unwrap();
        let index_dir = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(
            tmp.path(),
            &[
                (1, "removefirst", "original body", "normal", "thread-one"),
                (2, "retained", "tail body", "normal", "thread-two"),
            ],
        );
        let conn = DbConn::open_file(&db_path).unwrap();
        for migration in crate::schema::schema_migrations()
            .into_iter()
            .filter(|migration| migration.id.starts_with("v29_"))
        {
            conn.execute_sync(&migration.up, &[])
                .expect("install real clock migration");
        }
        init_bridge(index_dir.path()).unwrap();
        assert_eq!(backfill_from_db(&db_path).unwrap(), (2, 0));
        let initial_clock = lexical_change_clock(&conn).unwrap().unwrap();
        conn.execute_sync("BEGIN IMMEDIATE", &[]).unwrap();
        conn.execute_sync(
            "UPDATE messages SET body_md = 'rolledback' WHERE id = 1",
            &[],
        )
        .unwrap();
        assert_ne!(lexical_change_clock(&conn).unwrap(), Some(initial_clock));
        conn.execute_sync("ROLLBACK", &[]).unwrap();
        assert_eq!(lexical_change_clock(&conn).unwrap(), Some(initial_clock));
        assert_eq!(backfill_from_db(&db_path).unwrap(), (0, 2));

        conn.execute_sync(
            "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (3, 1, 1, 'appended', 'new tail', 2000000)",
            &[],
        )
        .unwrap();
        assert_eq!(
            lexical_change_clock(&conn)
                .unwrap()
                .unwrap()
                .rewrite_revision,
            initial_clock.rewrite_revision
        );
        assert_eq!(
            backfill_from_db(&db_path).unwrap(),
            (1, 0),
            "append only indexes its tail"
        );
        conn.execute_sync("DELETE FROM messages WHERE id = 1", &[])
            .unwrap();
        assert_eq!(backfill_from_db(&db_path).unwrap(), (2, 0));
        let bridge = get_bridge().unwrap();
        assert_eq!(fetch_index_message_stats(&bridge).unwrap().count, 2);
        assert!(
            bridge
                .search(&PlannerQuery {
                    text: "removefirst".to_string(),
                    doc_kind: DocKind::Message,
                    ..Default::default()
                })
                .is_empty()
        );
        assert_eq!(backfill_from_db(&db_path).unwrap(), (0, 2));
        // Replacement inserts must not be mistaken for append-only growth,
        // even when a real append in the same transaction advances MAX(id).
        conn.execute_sync("BEGIN IMMEDIATE", &[]).unwrap();
        conn.execute_sync(
            "INSERT OR REPLACE INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (2, 1, 1, 'replacement', 'replacedbody', 3000000)",
            &[],
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (4, 1, 1, 'lastappend', 'finalbody', 4000000)",
            &[],
        )
        .unwrap();
        conn.execute_sync("COMMIT", &[]).unwrap();
        assert_eq!(backfill_from_db(&db_path).unwrap(), (3, 0));
        assert_eq!(
            bridge
                .search(&PlannerQuery {
                    text: "replacement".to_string(),
                    doc_kind: DocKind::Message,
                    ..Default::default()
                })
                .len(),
            1
        );
        reset_bridge_for_tests();
    }

    #[test]
    fn source_scoped_ingestion_and_search_isolate_concurrent_mailboxes() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source_a = tempfile::tempdir().unwrap();
        let source_b = tempfile::tempdir().unwrap();
        let index_a = tempfile::tempdir().unwrap();
        let index_b = tempfile::tempdir().unwrap();
        let path_a = create_test_db(
            source_a.path(),
            &[(1, "mailboxamber", "body a", "normal", "thread-a")],
        );
        let path_b = create_test_db(
            source_b.path(),
            &[(1, "mailboxviolet", "body b", "normal", "thread-b")],
        );
        let conn_a = DbConn::open_file(&path_a).unwrap();
        let conn_b = DbConn::open_file(&path_b).unwrap();
        for conn in [&conn_a, &conn_b] {
            for migration in crate::schema::schema_migrations()
                .into_iter()
                .filter(|migration| migration.id.starts_with("v29_"))
            {
                conn.execute_sync(&migration.up, &[]).unwrap();
            }
        }
        init_bridge(index_a.path()).unwrap();
        backfill_from_db(&path_a).unwrap();
        let search_a = |text: &str| {
            search_database(
                &path_a,
                index_a.path(),
                &PlannerQuery {
                    text: text.to_string(),
                    doc_kind: DocKind::Message,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap()
        };

        // Delivery writes no index (br-kp1in.32). The query path catches up
        // from the committed row, including its nullable thread and empty
        // subject.
        conn_a
            .execute_sync(
                "INSERT INTO messages (id, project_id, sender_id, subject, body_md, \
                 thread_id, importance, created_ts) VALUES (2, 1, 1, '', 'freshbody', NULL, 'normal', 0)",
                &[],
            )
            .unwrap();
        let fresh = search_a("freshbody");
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].id, 2);
        assert_eq!(fresh[0].thread_id, None);
        // An edit of a committed row is caught up the same way.
        conn_a
            .execute_sync(
                "UPDATE messages SET body_md = 'latestbody' WHERE id = 2",
                &[],
            )
            .unwrap();
        for (text, expected) in [("latestbody", 1), ("freshbody", 0)] {
            assert_eq!(search_a(text).len(), expected, "query {text}");
        }
        backfill_from_db(&path_a).unwrap();

        for switch_to_b in [false, true] {
            if switch_to_b {
                init_or_switch_bridge(index_b.path()).unwrap();
                backfill_from_db(&path_b).unwrap();
            }
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                for (source, index_dir, expected, foreign) in [
                    (&path_a, index_a.path(), "mailboxamber", "mailboxviolet"),
                    (&path_b, index_b.path(), "mailboxviolet", "mailboxamber"),
                ] {
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        for (text, expected_count) in [(expected, 1), (foreign, 0)] {
                            let results = search_database(
                                source,
                                index_dir,
                                &PlannerQuery {
                                    text: text.to_string(),
                                    doc_kind: DocKind::Message,
                                    ..Default::default()
                                },
                            )
                            .unwrap()
                            .unwrap();
                            assert_eq!(
                                results.len(),
                                expected_count,
                                "source {source}, query {text}"
                            );
                        }
                    });
                }
            });
        }
        reset_bridge_for_tests();
    }

    #[test]
    fn delivery_writes_no_index_and_search_catches_up() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "existing", "original body", "normal", "thread-one")],
        );
        let conn = DbConn::open_file(&path).unwrap();
        for migration in crate::schema::schema_migrations()
            .into_iter()
            .filter(|migration| migration.id.starts_with("v29_"))
        {
            conn.execute_sync(&migration.up, &[]).unwrap();
        }
        init_bridge(index.path()).unwrap();
        backfill_from_db(&path).unwrap();
        let bridge = get_bridge().unwrap();
        let marker = std::fs::read(backfill_state_path(&bridge)).unwrap();
        let meta = std::fs::read(index.path().join("meta.json")).unwrap();
        conn.execute_sync(
            "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (2, 1, 1, 'deferrednotification', 'durable committed body', 2000000)",
            &[],
        )
        .unwrap();
        let epoch = crate::search_service::global_search_cache_epoch_for_tests();
        std::thread::scope(|scope| {
            let rebuild_guard = bridge.source_operation.lock().unwrap();
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let worker = scope.spawn(move || {
                crate::search_service::note_message_ingested();
                sender.send(()).unwrap();
            });
            let completed = receiver.recv_timeout(std::time::Duration::from_secs(5));
            // Release even on timeout so a regression cannot orphan the worker.
            drop(rebuild_guard);
            worker.join().unwrap();
            completed.expect("delivery must complete while rebuild owns the guard");
        });
        assert!(crate::search_service::global_search_cache_epoch_for_tests() > epoch);
        assert_eq!(std::fs::read(backfill_state_path(&bridge)).unwrap(), marker);
        assert_eq!(std::fs::read(index.path().join("meta.json")).unwrap(), meta);
        let results = search_database(
            &path,
            index.path(),
            &PlannerQuery {
                text: "deferrednotification AND \"durable committed body\"".to_string(),
                doc_kind: DocKind::Message,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, 2);
        assert_eq!(results[0].title, "deferrednotification");
        assert_eq!(backfill_from_db(&path).unwrap(), (0, 2));
        reset_bridge_for_tests();
    }

    /// br-kp1in.18: a message appended beyond the scanned id range while a
    /// backfill runs no longer rejects the whole scan (under steady writes a
    /// rebuild used to fail every retry); a message committed INSIDE the
    /// already-scanned range still does, because the scan missed it.
    #[test]
    fn backfill_seal_accepts_appends_beyond_its_range_but_not_inside_it() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (late_id, accepted) in [(5_000_i64, true), (3_000_i64, false)] {
            reset_bridge_for_tests();
            let tmp = tempfile::TempDir::new().unwrap();
            let index_dir = tempfile::TempDir::new().unwrap();
            let db_path = create_test_db(
                tmp.path(),
                &[(1, "originalsubject", "originalbody", "normal", "thread-one")],
            );
            let conn = DbConn::open_file(&db_path).unwrap();
            for migration in crate::schema::schema_migrations()
                .into_iter()
                .filter(|migration| migration.id.starts_with("v29_"))
            {
                conn.execute_sync(&migration.up, &[]).unwrap();
            }
            init_bridge(index_dir.path()).unwrap();
            assert_eq!(backfill_from_db(&db_path).unwrap(), (1, 0));
            // A multi-page pure append with a gap at 3,000 (an id allocated
            // but not yet committed when the next scan starts).
            conn.execute_sync("BEGIN IMMEDIATE", &[]).unwrap();
            for id in (2..=4_102).filter(|id| *id != 3_000) {
                conn.execute_sync(
                    "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                     VALUES (?, 1, 1, 'appendedsubject', 'appendedbody', 1000000)",
                    &[Value::BigInt(id)],
                )
                .unwrap();
            }
            conn.execute_sync("COMMIT", &[]).unwrap();
            let committed = std::rc::Rc::new(std::cell::Cell::new(false));
            BACKFILL_SCAN_OBSERVER.with(|observer| {
                let committed = committed.clone();
                *observer.borrow_mut() = Some(Box::new(move |indexed| {
                    if indexed >= 4_000 && !committed.replace(true) {
                        conn.execute_sync(
                            "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                             VALUES (?, 1, 1, 'latearrival', 'committed during the scan', 2000000)",
                            &[Value::BigInt(late_id)],
                        )
                        .expect("commit during the real backfill scan");
                    }
                }));
            });
            let result = backfill_from_db(&db_path);
            BACKFILL_SCAN_OBSERVER.with(|observer| {
                observer.borrow_mut().take();
            });
            assert!(
                committed.get(),
                "the concurrent commit must actually happen"
            );
            if accepted {
                assert_eq!(result.unwrap(), (4_100, 0), "late_id={late_id}");
                // The next pass picks the append up incrementally.
                assert_eq!(backfill_from_db(&db_path).unwrap(), (1, 0));
            } else {
                assert!(
                    result.unwrap_err().contains("source changed during scan"),
                    "a commit inside the scanned range must not be published as covered"
                );
            }
            reset_bridge_for_tests();
        }
    }

    /// br-kp1in.18 / br-kp1in.32: deliveries write no index, so rows appended
    /// after the marker leave the index a clean prefix and the next backfill
    /// appends only them. An index written by an older version (which indexed
    /// some deliveries live and skipped others) has holes above the marker:
    /// it resumes after a complete marker instead of rebuilding. It never
    /// trusts an incomplete one; the holes are then located by id in the index
    /// and re-ingested, which also avoids the rebuild.
    #[test]
    fn unindexed_deliveries_resume_from_marker_instead_of_full_rebuild() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (marker_complete, legacy_hole) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            reset_bridge_for_tests();
            let source = tempfile::tempdir().unwrap();
            let index = tempfile::tempdir().unwrap();
            let path = create_test_db(
                source.path(),
                &[
                    (1, "alpha", "first body", "normal", "thread-one"),
                    (2, "beta", "second body", "normal", "thread-one"),
                    (3, "gamma", "third body", "normal", "thread-one"),
                ],
            );
            let conn = DbConn::open_file(&path).unwrap();
            for migration in crate::schema::schema_migrations()
                .into_iter()
                .filter(|migration| migration.id.starts_with("v29_"))
            {
                conn.execute_sync(&migration.up, &[]).unwrap();
            }
            init_bridge(index.path()).unwrap();
            // Ingesting passes report (documents indexed, 0).
            assert_eq!(backfill_from_db(&path).unwrap(), (3, 0));
            let bridge = get_bridge().unwrap();
            if !marker_complete {
                let marker_path = backfill_state_path(&bridge);
                let mut marker: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
                marker["index_stats"]["count"] = serde_json::json!(2);
                std::fs::write(&marker_path, serde_json::to_vec(&marker).unwrap()).unwrap();
            }
            for id in 4..=6 {
                conn.execute_sync(
                    &format!(
                        "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                         VALUES ({id}, 1, 1, 'appended{id}', 'appended body {id}', {id}000000)"
                    ),
                    &[],
                )
                .unwrap();
            }
            // Deliveries 4..=6 wrote no index (br-kp1in.32). The legacy shape
            // is what an older version left behind: 6 indexed live, 4 and 5
            // skipped.
            if legacy_hole {
                let handles = bridge.handles();
                let live = make_indexable(6, "appended6", "appended body 6");
                with_tantivy_writer_policy(&bridge, WriterBusyPolicy::Retry, None, |writer| {
                    upsert_indexable_message(writer, handles, &live)?;
                    writer
                        .commit()
                        .map_err(|e| format!("Tantivy commit error: {e}"))?;
                    Ok(())
                })
                .unwrap();
            }
            assert_eq!(
                backfill_from_db(&path).unwrap(),
                (3, 0),
                "marker_complete={marker_complete} legacy_hole={legacy_hole}: append a clean \
                 prefix; resume a holed index after a complete marker, or find its holes by id"
            );
            let hits = search_database(
                &path,
                index.path(),
                &PlannerQuery {
                    text: "appended4".to_string(),
                    doc_kind: DocKind::Message,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
            assert_eq!(hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), vec![4]);
            reset_bridge_for_tests();
        }
    }

    /// A delivery that commits after a higher id was indexed (ids are allocated
    /// before commit) is re-ingested from just below it, not by rebuilding the
    /// whole index; a rewrite of an existing message still rebuilds.
    #[test]
    fn late_commit_below_the_index_maximum_is_repaired_without_a_full_rebuild() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let rows: Vec<(i64, String, String)> = (1..=10)
            .map(|id| (id, format!("early{id}"), format!("early body {id}")))
            .collect();
        let seeded: Vec<(i64, &str, &str, &str, &str)> = rows
            .iter()
            .map(|(id, subject, body)| {
                (*id, subject.as_str(), body.as_str(), "normal", "thread-one")
            })
            .collect();
        let path = create_test_db(source.path(), &seeded);
        let conn = DbConn::open_file(&path).unwrap();
        for migration in crate::schema::schema_migrations()
            .into_iter()
            .filter(|migration| migration.id.starts_with("v29_"))
        {
            conn.execute_sync(&migration.up, &[]).unwrap();
        }
        let insert = |id: i64| {
            conn.execute_sync(
                &format!(
                    "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                     VALUES ({id}, 1, 1, 'late{id}', 'late body {id}', {id}000000)"
                ),
                &[],
            )
            .unwrap();
        };
        init_bridge(index.path()).unwrap();
        assert_eq!(backfill_from_db(&path).unwrap(), (10, 0));
        // Id 12 commits and is indexed while id 11 is still in flight.
        insert(12);
        assert_eq!(backfill_from_db(&path).unwrap(), (1, 0));
        insert(11);
        assert_eq!(
            backfill_from_db(&path).unwrap(),
            (2, 0),
            "re-ingest 11 and 12 only, not all 12 messages"
        );
        let hits = search_database(
            &path,
            index.path(),
            &PlannerQuery {
                text: "late11".to_string(),
                doc_kind: DocKind::Message,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), vec![11]);
        assert_eq!(backfill_from_db(&path).unwrap().0, 0, "nothing left to do");

        // Negative: a rewrite is not an append; the whole index is rebuilt.
        conn.execute_sync("UPDATE messages SET subject = 'edited' WHERE id = 3", &[])
            .unwrap();
        assert_eq!(backfill_from_db(&path).unwrap(), (12, 0));
        reset_bridge_for_tests();
    }

    /// br-ekdk1: searches queued behind one catch-up share it and still see
    /// every write that completed before they started; a search that arrives
    /// after a catch-up finished runs its own.
    #[test]
    fn queued_searches_share_one_catch_up_and_later_searches_still_catch_up() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source = tempfile::tempdir().unwrap();
        let index = tempfile::tempdir().unwrap();
        let path = create_test_db(
            source.path(),
            &[(1, "seeded", "seeded body", "normal", "thread-one")],
        );
        let conn = DbConn::open_file(&path).unwrap();
        for migration in crate::schema::schema_migrations()
            .into_iter()
            .filter(|migration| migration.id.starts_with("v29_"))
        {
            conn.execute_sync(&migration.up, &[]).unwrap();
        }
        let insert = |id: i64, word: &str| {
            conn.execute_sync(
                &format!(
                    "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                     VALUES ({id}, 1, 1, '{word}', '{word} body', {id}000000)"
                ),
                &[],
            )
            .unwrap();
        };
        let search = |path: &str, index_dir: &Path, word: &str| -> Vec<i64> {
            search_database(
                path,
                index_dir,
                &PlannerQuery {
                    text: word.to_string(),
                    doc_kind: DocKind::Message,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap()
            .iter()
            .map(|hit| hit.id)
            .collect()
        };
        init_bridge(index.path()).unwrap();
        assert_eq!(search(&path, index.path(), "seeded"), vec![1]);
        let bridge = get_bridge().unwrap();
        let catch_ups = || bridge.catch_ups_started.load(Ordering::Acquire);
        let before = catch_ups();

        insert(2, "queued");
        let start = Arc::new(std::sync::Barrier::new(4));
        let hold = bridge
            .source_operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let searchers: Vec<_> = (0..3)
            .map(|_| {
                let (path, index_dir, start) =
                    (path.clone(), index.path().to_path_buf(), Arc::clone(&start));
                std::thread::spawn(move || {
                    start.wait();
                    search(&path, &index_dir, "queued")
                })
            })
            .collect();
        start.wait();
        // Let all three record their arrival and block on the source lock.
        std::thread::sleep(std::time::Duration::from_millis(500));
        drop(hold);
        for searcher in searchers {
            assert_eq!(
                searcher.join().unwrap(),
                vec![2],
                "a write before the search is found"
            );
        }
        assert_eq!(
            catch_ups() - before,
            1,
            "one catch-up serves the queued searches"
        );

        // Negative: a search after that catch-up finished runs its own.
        insert(3, "later");
        assert_eq!(search(&path, index.path(), "later"), vec![3]);
        assert_eq!(catch_ups() - before, 2);
        reset_bridge_for_tests();
    }

    #[test]
    fn backfill_refuses_source_mutation_without_publishing_partial_documents() {
        assert_backfill_refuses_source_mutation(true);
    }

    #[test]
    fn interactive_search_retries_rejected_scan_and_returns_committed_edit() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let tmp = tempfile::TempDir::new().unwrap();
        let index_dir = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(
            tmp.path(),
            &[(1, "beforechange", "body", "normal", "thread-one")],
        );
        let conn = DbConn::open_file(&db_path).unwrap();
        for migration in crate::schema::schema_migrations()
            .into_iter()
            .filter(|migration| migration.id.starts_with("v29_"))
        {
            conn.execute_sync(&migration.up, &[]).unwrap();
        }
        init_bridge(index_dir.path()).unwrap();
        let scans = std::rc::Rc::new(std::cell::Cell::new(0));
        BACKFILL_SCAN_OBSERVER.with(|observer| {
            let scans = scans.clone();
            *observer.borrow_mut() = Some(Box::new(move |_| {
                scans.set(scans.get() + 1);
                if scans.get() == 1 {
                    conn.execute_sync(
                        "UPDATE messages SET subject = 'afterchange' WHERE id = 1",
                        &[],
                    )
                    .expect("commit a real edit during the first scan");
                }
            }));
        });
        let result = search_database(
            &db_path,
            index_dir.path(),
            &PlannerQuery {
                text: "afterchange".to_string(),
                doc_kind: DocKind::Message,
                ..Default::default()
            },
        );
        BACKFILL_SCAN_OBSERVER.with(|observer| {
            observer.borrow_mut().take();
        });
        let rows = result
            .expect("retry the rejected scan")
            .expect("active bridge");
        assert_eq!(
            scans.get(),
            2,
            "one rejected scan followed by one successful scan"
        );
        assert_eq!(
            rows.len(),
            1,
            "the newly committed subject must be searchable"
        );
        assert_eq!(
            fetch_index_message_stats(&get_bridge().unwrap())
                .unwrap()
                .count,
            1
        );
        reset_bridge_for_tests();
    }

    #[test]
    fn backfill_without_clock_refuses_source_mutation_without_publication() {
        assert_backfill_refuses_source_mutation(false);
    }

    fn assert_backfill_refuses_source_mutation(install_clock: bool) {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let tmp = tempfile::TempDir::new().unwrap();
        let index_dir = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(
            tmp.path(),
            &[(1, "originalsubject", "originalbody", "normal", "thread-one")],
        );
        let conn = DbConn::open_file(&db_path).unwrap();
        if install_clock {
            for migration in crate::schema::schema_migrations()
                .into_iter()
                .filter(|migration| migration.id.starts_with("v29_"))
            {
                conn.execute_sync(&migration.up, &[]).unwrap();
            }
        }
        init_bridge(index_dir.path()).unwrap();
        assert_eq!(backfill_from_db(&db_path).unwrap(), (1, 0));
        let bridge = get_bridge().unwrap();
        let marker_before = std::fs::read(backfill_state_path(&bridge)).unwrap();
        let meta_before = std::fs::read(index_dir.path().join("meta.json")).unwrap();
        conn.execute_sync("BEGIN IMMEDIATE", &[]).unwrap();
        for id in 2..=4_102 {
            conn.execute_sync(
                "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                 VALUES (?, 1, 1, 'pendingtail', 'tailbody', 1000000)",
                &[Value::BigInt(id)],
            )
            .unwrap();
        }
        conn.execute_sync("COMMIT", &[]).unwrap();
        // Force a rebuild so failure would previously expose a partially
        // replaced index after its first 4,000-document commit.
        conn.execute_sync(
            "UPDATE messages SET body_md = 'before scan' WHERE id = 1",
            &[],
        )
        .unwrap();
        let changed = std::rc::Rc::new(std::cell::Cell::new(false));
        let scanned = std::rc::Rc::new(std::cell::Cell::new(0));
        BACKFILL_SCAN_OBSERVER.with(|observer| {
            let changed = changed.clone();
            let scanned = scanned.clone();
            *observer.borrow_mut() = Some(Box::new(move |indexed| {
                scanned.set(indexed);
                if indexed >= 4_000 && !changed.replace(true) {
                    conn.execute_sync(
                        "UPDATE messages SET subject = 'concurrentchange' WHERE id = 1",
                        &[],
                    )
                    .expect("commit through a second real runtime connection");
                    conn.execute_sync(
                        "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                         VALUES (5000, 1, 1, 'arrivedduringbackfill', 'later delivery', 2000000)",
                        &[],
                    )
                    .expect("append above the scan bound during real backfill");
                }
            }));
        });
        let result = backfill_from_db(&db_path);
        BACKFILL_SCAN_OBSERVER.with(|observer| {
            observer.borrow_mut().take();
        });
        assert!(changed.get(), "the source mutation must actually execute");
        assert_eq!(scanned.get(), 4_102, "a scan must not chase new tail IDs");
        assert!(result.unwrap_err().contains("source changed during scan"));
        assert_eq!(
            std::fs::read(backfill_state_path(&bridge)).unwrap(),
            marker_before
        );
        assert_eq!(
            std::fs::read(index_dir.path().join("meta.json")).unwrap(),
            meta_before
        );
        assert_eq!(fetch_index_message_stats(&bridge).unwrap().count, 1);
        assert_eq!(
            bridge
                .search(&PlannerQuery {
                    text: "originalsubject".to_string(),
                    doc_kind: DocKind::Message,
                    ..Default::default()
                })
                .len(),
            1
        );
        assert_eq!(backfill_from_db(&db_path).unwrap(), (4_103, 0));
        assert_eq!(fetch_index_message_stats(&bridge).unwrap().count, 4_103);
        assert_eq!(
            bridge
                .search(&PlannerQuery {
                    text: "arrivedduringbackfill".to_string(),
                    doc_kind: DocKind::Message,
                    ..Default::default()
                })
                .len(),
            1
        );
        reset_bridge_for_tests();
    }

    #[test]
    fn read_only_live_backfill_preserves_source_and_publishes_real_rows() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source = tempfile::TempDir::new().unwrap();
        let source_root = source.path().canonicalize().unwrap();
        let index = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(
            &source_root,
            &[(
                1,
                "guarded refresh",
                "persistent result",
                "normal",
                "thread-one",
            )],
        );
        let source_bytes = || {
            std::fs::read_dir(source.path())
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (entry.file_name(), std::fs::read(entry.path()).unwrap())
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = source_bytes();
        backfill_read_only_live(&db_path, index.path()).expect("guarded native refresh");
        assert_eq!(
            source_bytes(),
            before,
            "all database and sidecar bytes stay unchanged"
        );
        let bridge = get_bridge().unwrap();
        let state = read_backfill_state(&bridge).expect("durable live marker");
        assert_eq!(state.db_path, db_path);
        assert_eq!(state.db_stats.count, 1);
        let results = bridge.search(&PlannerQuery {
            text: "guarded".to_string(),
            doc_kind: DocKind::Message,
            ..Default::default()
        });
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, 1);
        backfill_read_only_live(&db_path, index.path()).expect("repeat guarded refresh");
        assert_eq!(
            source_bytes(),
            before,
            "a freshness skip is source-neutral too"
        );
        reset_bridge_for_tests();
    }

    #[test]
    fn read_only_live_backfill_refuses_missing_namespace_without_writable_fallback() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let source = tempfile::TempDir::new().unwrap();
        let index = tempfile::TempDir::new().unwrap();
        let db_path = source.path().join("canonical.sqlite3");
        let conn = crate::CanonicalDbConn::open_file(db_path.to_str().unwrap()).unwrap();
        conn.execute_raw("CREATE TABLE original (id INTEGER);")
            .unwrap();
        drop(conn);
        let before = std::fs::read(&db_path).unwrap();
        let error = backfill_read_only_live(db_path.to_str().unwrap(), index.path()).unwrap_err();
        assert!(error.contains("namespace"), "unexpected refusal: {error}");
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
        assert_eq!(std::fs::read_dir(source.path()).unwrap().count(), 1);
        assert!(!index.path().join("backfill_state.json").exists());
        reset_bridge_for_tests();
    }

    /// A snapshot source with the real change clock and a logical generation,
    /// as every current mailbox has them.
    fn clocked_private_snapshot_source(
        dir: &std::path::Path,
        messages: &[(i64, &str, &str, &str, &str)],
    ) -> String {
        let db_path = create_test_db(dir, messages);
        let conn = DbConn::open_file(&db_path).unwrap();
        for migration in crate::schema::schema_migrations()
            .into_iter()
            .filter(|migration| migration.id.starts_with("v29_"))
        {
            conn.execute_sync(&migration.up, &[])
                .expect("install real clock migration");
        }
        conn.execute_sync(
            "CREATE TABLE db_identity (singleton INTEGER PRIMARY KEY, generation_id TEXT NOT NULL)",
            &[],
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO db_identity VALUES (0, 'snapshot-generation')",
            &[],
        )
        .unwrap();
        crate::close_db_conn(conn, "clocked snapshot fixture");
        db_path
    }

    fn private_snapshot_ids(db_path: &str, text: &str) -> Vec<i64> {
        let query = PlannerQuery {
            text: text.to_string(),
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        search_private_snapshot(None, db_path, &query)
            .unwrap()
            .iter()
            .map(|result| result.id)
            .collect()
    }

    #[test]
    fn private_snapshot_searches_of_an_unchanged_source_share_one_index() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let one = tempfile::TempDir::new().unwrap();
        let sequential = clocked_private_snapshot_source(
            one.path(),
            &[(1, "sharedphrase", "first body", "normal", "thread-one")],
        );
        for _ in 0..3 {
            assert_eq!(private_snapshot_ids(&sequential, "sharedphrase"), vec![1]);
        }
        assert_eq!(
            private_snapshot_builds(&sequential),
            1,
            "three searches of one unchanged source build one index"
        );

        // Searches that arrive together wait for one build, not one each.
        let two = tempfile::TempDir::new().unwrap();
        let together = clocked_private_snapshot_source(
            two.path(),
            &[(7, "togetherphrase", "second body", "normal", "thread-two")],
        );
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    assert_eq!(private_snapshot_ids(&together, "togetherphrase"), vec![7]);
                });
            }
        });
        assert_eq!(
            private_snapshot_builds(&together),
            1,
            "four concurrent searches of one unchanged source build one index"
        );
        // Each source is answered from its own index.
        assert_eq!(
            private_snapshot_ids(&together, "sharedphrase"),
            [] as [i64; 0]
        );
        assert_eq!(
            private_snapshot_ids(&sequential, "togetherphrase"),
            [] as [i64; 0]
        );
    }

    #[test]
    fn a_changed_private_snapshot_source_is_never_answered_from_an_older_index() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = clocked_private_snapshot_source(
            tmp.path(),
            &[(1, "firstphrase", "first body", "normal", "thread-one")],
        );
        assert_eq!(private_snapshot_ids(&db_path, "firstphrase"), vec![1]);
        assert_eq!(private_snapshot_builds(&db_path), 1);

        // An edit inside the same file moves its change clock.
        let conn = DbConn::open_file(&db_path).unwrap();
        let replacement_path = tmp.path().join("replacement.sqlite3");
        conn.execute_sync(
            "VACUUM INTO ?",
            &[Value::Text(replacement_path.to_str().unwrap().to_string())],
        )
        .unwrap();
        conn.execute_sync(
            "UPDATE messages SET subject = 'firstbranch' WHERE id = 1",
            &[],
        )
        .unwrap();
        assert_eq!(private_snapshot_ids(&db_path, "firstbranch"), vec![1]);
        assert_eq!(
            private_snapshot_ids(&db_path, "firstphrase"),
            [] as [i64; 0]
        );
        assert_eq!(
            private_snapshot_builds(&db_path),
            2,
            "the edited source is indexed again, once"
        );

        // A restored file can keep the generation and every clock value; only
        // its file identity tells it apart.
        let replacement = DbConn::open_file(replacement_path.to_str().unwrap()).unwrap();
        replacement
            .execute_sync(
                "UPDATE messages SET subject = 'restoredbranch' WHERE id = 1",
                &[],
            )
            .unwrap();
        assert_eq!(
            lexical_change_clock(&conn).unwrap(),
            lexical_change_clock(&replacement).unwrap()
        );
        assert_eq!(
            crate::queries::db_generation_id_conn(&conn),
            crate::queries::db_generation_id_conn(&replacement)
        );
        conn.execute_raw("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        replacement
            .execute_raw("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        crate::close_db_conn(conn, "source before replacement");
        crate::close_db_conn(replacement, "replacement before promotion");
        let before = sqlite_file_backfill_fingerprint(&db_path).unwrap();
        std::fs::rename(&db_path, tmp.path().join("retained-original.sqlite3")).unwrap();
        std::fs::rename(&replacement_path, &db_path).unwrap();
        assert_ne!(
            before,
            sqlite_file_backfill_fingerprint(&db_path).unwrap(),
            "the fixture must replace the actual source file"
        );
        assert_eq!(private_snapshot_ids(&db_path, "restoredbranch"), vec![1]);
        assert_eq!(
            private_snapshot_ids(&db_path, "firstbranch"),
            [] as [i64; 0]
        );
        assert_eq!(private_snapshot_builds(&db_path), 3);
    }

    #[test]
    fn private_snapshot_search_keeps_live_index_and_marker_unchanged() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let tmp = tempfile::TempDir::new().unwrap();
        let index_dir = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(
            tmp.path(),
            &[(
                1,
                "snapshot phrase",
                "old snapshot body",
                "normal",
                "thread-one",
            )],
        );
        let snapshot_path = tmp.path().join("private.sqlite3");
        let conn = DbConn::open_file(&db_path).unwrap();
        conn.execute_sync(
            "VACUUM INTO ?",
            &[Value::Text(snapshot_path.to_str().unwrap().to_string())],
        )
        .expect("materialize a real runtime snapshot");
        conn.execute_sync(
            "UPDATE messages SET subject = 'live replacement', body_md = 'current live body' WHERE id = 1",
            &[],
        ).unwrap();
        init_bridge(index_dir.path()).unwrap();
        assert_eq!(backfill_from_db(&db_path).unwrap(), (1, 0));
        let live_bridge = get_bridge().unwrap();
        let index_bytes = || {
            std::fs::read_dir(index_dir.path())
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (entry.file_name(), std::fs::read(entry.path()).unwrap())
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = index_bytes();
        let epoch_before = crate::search_service::global_search_cache_epoch_for_tests();
        let query = PlannerQuery {
            text: "\"snapshot phrase\"".to_string(),
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        let results =
            search_private_snapshot(None, snapshot_path.to_str().unwrap(), &query).unwrap();
        assert_eq!(results.len(), 1, "snapshot retains phrase-search semantics");
        assert_eq!(results[0].id, 1);
        assert_eq!(
            index_bytes(),
            before,
            "all canonical index and marker bytes stay unchanged"
        );
        assert!(Arc::ptr_eq(&live_bridge, &get_bridge().unwrap()));
        assert_eq!(
            crate::search_service::global_search_cache_epoch_for_tests(),
            epoch_before
        );
        assert!(
            live_bridge.search(&query).is_empty(),
            "live contents remain current"
        );
        let refused = backfill_from_db_as(snapshot_path.to_str().unwrap(), Some(&db_path));
        assert!(refused.unwrap_err().contains("cannot publish"));
        assert_eq!(index_bytes(), before);
        reset_bridge_for_tests();
    }

    #[test]
    fn backfill_rebuilds_replaced_source_with_equal_generation_and_clock() {
        let _guard = BRIDGE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_bridge_for_tests();
        let tmp = tempfile::TempDir::new().unwrap();
        let index_dir = tempfile::TempDir::new().unwrap();
        let db_path = create_test_db(
            tmp.path(),
            &[
                (1, "initialsubject", "initialbody", "normal", "thread-one"),
                (2, "unchanged", "tail body", "normal", "thread-two"),
            ],
        );
        let conn = DbConn::open_file(&db_path).unwrap();
        for migration in crate::schema::schema_migrations()
            .into_iter()
            .filter(|migration| migration.id.starts_with("v29_"))
        {
            conn.execute_sync(&migration.up, &[]).unwrap();
        }
        conn.execute_sync(
            "CREATE TABLE db_identity (singleton INTEGER PRIMARY KEY, generation_id TEXT NOT NULL)",
            &[],
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO db_identity VALUES (0, 'restored-generation')",
            &[],
        )
        .unwrap();
        let replacement_path = tmp.path().join("replacement.sqlite3");
        conn.execute_sync(
            "VACUUM INTO ?",
            &[Value::Text(replacement_path.to_str().unwrap().to_string())],
        )
        .unwrap();
        conn.execute_sync(
            "UPDATE messages SET subject = 'firstbranch' WHERE id = 1",
            &[],
        )
        .unwrap();
        let replacement = DbConn::open_file(replacement_path.to_str().unwrap()).unwrap();
        replacement
            .execute_sync(
                "UPDATE messages SET subject = 'restoredbranch' WHERE id = 1",
                &[],
            )
            .unwrap();
        assert_eq!(
            lexical_change_clock(&conn).unwrap(),
            lexical_change_clock(&replacement).unwrap()
        );
        assert_eq!(
            crate::queries::db_generation_id_conn(&conn),
            crate::queries::db_generation_id_conn(&replacement)
        );
        conn.execute_raw("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        replacement
            .execute_raw("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        crate::close_db_conn(conn, "source before replacement");
        crate::close_db_conn(replacement, "replacement before promotion");
        init_bridge(index_dir.path()).unwrap();
        assert_eq!(backfill_from_db(&db_path).unwrap(), (2, 0));
        let before = sqlite_file_backfill_fingerprint(&db_path).unwrap();
        std::fs::rename(&db_path, tmp.path().join("retained-original.sqlite3")).unwrap();
        std::fs::rename(&replacement_path, &db_path).unwrap();
        let after = sqlite_file_backfill_fingerprint(&db_path).unwrap();
        assert_ne!(
            before, after,
            "the fixture must replace the actual source file"
        );
        backfill_from_db(&db_path).unwrap();
        let bridge = get_bridge().unwrap();
        let query = PlannerQuery {
            text: "restoredbranch".to_string(),
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        assert_eq!(
            bridge.search(&query).len(),
            1,
            "restored text must replace the prior branch"
        );
        assert!(
            bridge
                .search(&PlannerQuery {
                    text: "firstbranch".to_string(),
                    ..query
                })
                .is_empty()
        );
        reset_bridge_for_tests();
    }

    #[test]
    fn fetch_db_message_watermark_handles_empty_messages_without_coalesce() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT)",
            &[],
        )
        .expect("create messages");

        let watermark = fetch_db_message_watermark(&conn, None).expect("watermark query");
        assert_eq!(watermark.max_id, 0);
        assert_eq!(watermark.sequence, 0);
    }

    #[test]
    fn fetch_db_message_watermark_treats_missing_messages_table_as_empty() {
        let conn = DbConn::open_memory().expect("open in-memory db");

        let watermark = fetch_db_message_watermark(&conn, None).expect("watermark query");
        assert_eq!(watermark.max_id, 0);
        assert_eq!(watermark.sequence, 0);
    }

    #[test]
    fn fetch_db_message_stats_handles_empty_messages_without_coalesce() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT)",
            &[],
        )
        .expect("create messages");

        let stats = fetch_db_message_stats(&conn, None).expect("stats query");
        assert_eq!(stats.count, 0);
        assert_eq!(stats.max_id, 0);
    }

    #[test]
    fn fetch_db_message_stats_treats_missing_messages_table_as_empty() {
        let conn = DbConn::open_memory().expect("open in-memory db");

        let stats = fetch_db_message_stats(&conn, None).expect("stats query");
        assert_eq!(stats.count, 0);
        assert_eq!(stats.max_id, 0);
    }

    // ── Batch indexing edge-case tests ──────────────────────────────────────

    #[test]
    fn batch_index_empty_fields_do_not_crash() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let msg = IndexableMessage {
            id: 1,
            project_id: 0,
            project_slug: String::new(),
            sender_name: String::new(),
            subject: String::new(),
            body_md: String::new(),
            thread_id: None,
            importance: String::new(),
            created_ts: 0,
        };

        #[allow(clippy::cast_sign_loss)]
        let id_u64 = msg.id as u64;
        #[allow(clippy::cast_sign_loss)]
        let project_id_u64 = msg.project_id as u64;

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        writer
            .add_document(doc!(
                handles.id => id_u64,
                handles.doc_kind => "message",
                handles.subject => msg.subject.as_str(),
                handles.body => msg.body_md.as_str(),
                handles.sender => msg.sender_name.as_str(),
                handles.project_slug => msg.project_slug.as_str(),
                handles.project_id => project_id_u64,
                handles.thread_id => msg.thread_id.as_deref().unwrap_or(""),
                handles.importance => msg.importance.as_str(),
                handles.created_ts => msg.created_ts
            ))
            .unwrap();
        writer.commit().unwrap();

        let reader = bridge.index().reader().unwrap();
        assert_eq!(
            reader.searcher().num_docs(),
            1,
            "empty-field message should still index"
        );
    }

    #[test]
    fn batch_index_duplicate_ids_creates_separate_docs() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        for _ in 0..3 {
            writer
                .add_document(doc!(
                    handles.id => 1u64,
                    handles.doc_kind => "message",
                    handles.subject => "Same ID",
                    handles.body => "Same body",
                    handles.sender => "Agent",
                    handles.project_slug => "proj",
                    handles.project_id => 1u64,
                    handles.thread_id => "",
                    handles.importance => "normal",
                    handles.created_ts => 0i64
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        let reader = bridge.index().reader().unwrap();
        // Tantivy doesn't enforce uniqueness on `id` — all 3 docs are stored.
        assert_eq!(reader.searcher().num_docs(), 3);
    }

    #[test]
    fn batch_index_many_messages_searchable() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        let topics = [
            "database migration",
            "API endpoint",
            "authentication flow",
            "deployment pipeline",
            "error handling",
        ];
        for (i, topic) in topics.iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            let id = (i + 1) as u64;
            writer
                .add_document(doc!(
                    handles.id => id,
                    handles.doc_kind => "message",
                    handles.subject => format!("Topic: {topic}"),
                    handles.body => format!("Detailed discussion about {topic} improvements"),
                    handles.sender => "TestAgent",
                    handles.project_slug => "backend",
                    handles.project_id => 1u64,
                    handles.thread_id => format!("thread-{id}"),
                    handles.importance => "normal",
                    handles.created_ts => i64::try_from(i).unwrap_or(0) * 1_000_000
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        let reader = bridge.index().reader().unwrap();
        assert_eq!(reader.searcher().num_docs(), 5);

        // Search for specific topic.
        let query = PlannerQuery {
            text: "authentication".to_string(),
            doc_kind: DocKind::Message,
            project_id: Some(1),
            ..Default::default()
        };
        let results = bridge.search(&query);
        assert!(
            !results.is_empty(),
            "should find message about authentication"
        );
        assert_eq!(results[0].id, 3, "authentication message has id=3");
    }

    #[test]
    fn batch_index_importance_filter_after_indexing() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        let importances = ["normal", "high", "urgent", "low"];
        for (i, imp) in importances.iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            let id = (i + 1) as u64;
            writer
                .add_document(doc!(
                    handles.id => id,
                    handles.doc_kind => "message",
                    handles.subject => format!("Message with {imp} importance"),
                    handles.body => format!("Body with {imp} content"),
                    handles.sender => "Agent",
                    handles.project_slug => "proj",
                    handles.project_id => 1u64,
                    handles.thread_id => "",
                    handles.importance => *imp,
                    handles.created_ts => 0i64
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        // Search with importance filter.
        let query = PlannerQuery {
            text: "importance".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::Urgent],
            project_id: Some(1),
            ..Default::default()
        };
        let results = bridge.search(&query);
        assert!(!results.is_empty(), "should find urgent messages");
        // All matching results should have urgent importance.
        for r in &results {
            assert_eq!(
                r.importance.as_deref(),
                Some("urgent"),
                "importance filter should only return urgent"
            );
        }
    }

    #[test]
    fn batch_index_high_only_filter_excludes_urgent_matches() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        for (id, importance) in [(1_u64, "high"), (2_u64, "urgent"), (3_u64, "high")] {
            writer
                .add_document(doc!(
                    handles.id => id,
                    handles.doc_kind => "message",
                    handles.subject => "importance exactness",
                    handles.body => "importance exactness body",
                    handles.sender => "Agent",
                    handles.project_slug => "proj",
                    handles.project_id => 1u64,
                    handles.thread_id => "",
                    handles.importance => importance,
                    handles.created_ts => 0i64
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        let query = PlannerQuery {
            text: "importance".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::High],
            project_id: Some(1),
            ..Default::default()
        };
        let results = bridge.search(&query);
        assert_eq!(
            results.len(),
            2,
            "only high-importance documents should remain"
        );
        assert!(
            results
                .iter()
                .all(|result| result.importance.as_deref() == Some("high"))
        );
    }

    #[test]
    fn batch_index_mixed_importance_filter_returns_exact_requested_set() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        for (id, importance) in [
            (1_u64, "normal"),
            (2_u64, "high"),
            (3_u64, "urgent"),
            (4_u64, "low"),
        ] {
            writer
                .add_document(doc!(
                    handles.id => id,
                    handles.doc_kind => "message",
                    handles.subject => "importance mixed",
                    handles.body => "importance mixed body",
                    handles.sender => "Agent",
                    handles.project_slug => "proj",
                    handles.project_id => 1u64,
                    handles.thread_id => "",
                    handles.importance => importance,
                    handles.created_ts => 0i64
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        let query = PlannerQuery {
            text: "importance".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::High, Importance::Low],
            project_id: Some(1),
            ..Default::default()
        };
        let results = bridge.search(&query);
        let returned: BTreeSet<&str> = results
            .iter()
            .map(|result| result.importance.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(returned, BTreeSet::from(["high", "low"]));
    }

    #[test]
    fn batch_index_sender_filter_after_indexing() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        let senders = ["AlphaAgent", "BetaAgent", "AlphaAgent"];
        for (i, sender) in senders.iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            let id = (i + 1) as u64;
            writer
                .add_document(doc!(
                    handles.id => id,
                    handles.doc_kind => "message",
                    handles.subject => format!("From {sender}"),
                    handles.body => "Search engine testing content",
                    handles.sender => *sender,
                    handles.project_slug => "proj",
                    handles.project_id => 1u64,
                    handles.thread_id => "",
                    handles.importance => "normal",
                    handles.created_ts => 0i64
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        // Search with agent_name filter.
        let query = PlannerQuery {
            text: "search engine".to_string(),
            doc_kind: DocKind::Message,
            direction: Some(Direction::Outbox),
            agent_name: Some("AlphaAgent".to_string()),
            project_id: Some(1),
            ..Default::default()
        };
        let results = bridge.search(&query);
        assert_eq!(results.len(), 2, "should find 2 messages from AlphaAgent");
        for r in &results {
            assert_eq!(
                r.from_agent.as_deref(),
                Some("AlphaAgent"),
                "agent_name filter should only return AlphaAgent"
            );
        }
    }

    #[test]
    fn batch_index_project_filter_isolates_projects() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        // Index messages in two different projects.
        for project_id in [1u64, 2u64] {
            writer
                .add_document(doc!(
                    handles.id => project_id * 100,
                    handles.doc_kind => "message",
                    handles.subject => "Shared topic across projects",
                    handles.body => "Content mentioning deployment pipeline",
                    handles.sender => "Agent",
                    handles.project_slug => format!("project-{project_id}"),
                    handles.project_id => project_id,
                    handles.thread_id => "",
                    handles.importance => "normal",
                    handles.created_ts => 0i64
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        // Search with project_id=1 should only find that project's message.
        let query = PlannerQuery {
            text: "deployment".to_string(),
            doc_kind: DocKind::Message,
            project_id: Some(1),
            ..Default::default()
        };
        let results = bridge.search(&query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, 100);
    }

    #[test]
    fn batch_index_thread_id_filter() {
        let bridge = TantivyBridge::in_memory();
        let handles = bridge.handles();

        let mut writer = bridge.index().writer(15_000_000).unwrap();
        for i in 1..=4u64 {
            let thread = if i <= 2 { "thread-A" } else { "thread-B" };
            writer
                .add_document(doc!(
                    handles.id => i,
                    handles.doc_kind => "message",
                    handles.subject => format!("Message {i}"),
                    handles.body => "Relevant content for search",
                    handles.sender => "Agent",
                    handles.project_slug => "proj",
                    handles.project_id => 1u64,
                    handles.thread_id => thread,
                    handles.importance => "normal",
                    handles.created_ts => 0i64
                ))
                .unwrap();
        }
        writer.commit().unwrap();

        let query = PlannerQuery {
            text: "relevant content".to_string(),
            doc_kind: DocKind::Message,
            thread_id: Some("thread-A".to_string()),
            project_id: Some(1),
            ..Default::default()
        };
        let results = bridge.search(&query);
        assert_eq!(
            results.len(),
            2,
            "thread filter should return 2 messages from thread-A"
        );
    }

    #[test]
    fn resolve_search_sqlite_path_from_database_url_treats_three_slashes_as_absolute_even_when_relative_shadow_is_missing()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let absolute_db = dir
            .path()
            .canonicalize()
            .expect("canonical tempdir")
            .join("backfill-missing-relative.sqlite3");
        std::fs::write(&absolute_db, b"seed").expect("write absolute db");

        let relative_path = absolute_db
            .to_string_lossy()
            .trim_start_matches('/')
            .to_string();
        let relative_candidate = PathBuf::from(&relative_path);
        assert!(
            !relative_candidate.exists(),
            "relative shadow path should be absent so search backfill resolves the absolute candidate"
        );

        let db_url = format!("sqlite:///{}", relative_path);
        let resolved =
            resolve_search_sqlite_path_from_database_url(&db_url).expect("resolve search path");
        assert_eq!(
            resolved,
            absolute_db.to_string_lossy(),
            "search backfill should open the existing absolute candidate"
        );
    }

    #[test]
    fn backfill_url_path_extraction() {
        let cwd_relative_expectation = std::env::current_dir()
            .expect("cwd")
            .join("relative/path.db")
            .to_string_lossy()
            .into_owned();
        let cases = [
            ("sqlite+aiosqlite:///absolute/path.db", "/absolute/path.db"),
            (
                "sqlite://relative/path.db",
                // Host-less two-slash form is CWD-relative; the pool key is the
                // CWD-anchored identity, so the expectation derives from CWD.
                cwd_relative_expectation.as_str(),
            ),
            ("sqlite:////abs/path.db", "/abs/path.db"),
            ("/plain/path.db", "/plain/path.db"),
            ("path.db", "path.db"),
            ("sqlite:///:memory:", ":memory:"),
        ];
        for (input, expected) in &cases {
            let extracted = if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(input) {
                ":memory:".to_string()
            } else if let Some(path) =
                mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(input)
            {
                crate::pool::normalize_sqlite_path_for_pool_key(path.to_string_lossy().as_ref())
            } else {
                input.to_string()
            };
            assert_eq!(
                extracted, *expected,
                "URL prefix extraction failed for {input}"
            );
        }
    }
}
