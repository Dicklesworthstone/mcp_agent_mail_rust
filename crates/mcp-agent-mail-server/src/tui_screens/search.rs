//! Search Cockpit screen with query bar, facet rail, and results.
//!
//! Provides a unified search interface across messages, agents, and projects
//! using the global search planner and search service.  Facet toggles allow
//! composable filtering by document kind, importance, ack status, and more.

use ftui::layout::{Rect, Sides};
use ftui::text::{Line, Span, Text};
use ftui::widgets::Widget;
use ftui::widgets::block::Block;
use ftui::widgets::borders::{BorderType, Borders};
use ftui::widgets::paragraph::Paragraph;
use ftui::{
    Event, Frame, KeyCode, KeyEventKind, Modifiers, MouseButton, MouseEventKind, PackedRgba, Style,
};
use ftui_extras::charts::Sparkline;
use ftui_runtime::program::Cmd;
use ftui_widgets::StatefulWidget;
use ftui_widgets::input::TextInput;
use ftui_widgets::virtualized::{RenderItem, VirtualizedList, VirtualizedListState};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::mem::size_of;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use asupersync::Outcome;
use mcp_agent_mail_core::config::SearchEngine;
use mcp_agent_mail_db::search_planner::{
    DocKind, Importance, RankingMode, RecoverySuggestion, SearchQuery, TextFieldScope,
    ZeroResultGuidance,
};
use mcp_agent_mail_db::search_recipes::{
    MAX_RECIPES, QueryHistoryEntry, ScopeMode, SearchRecipe, delete_recipe, insert_history,
    insert_recipe, list_recent_history, list_recipes, prune_history, touch_recipe, update_recipe,
};
use mcp_agent_mail_db::search_service::{SEMANTIC_TIER_COMPILED, SearchOptions};
use mcp_agent_mail_db::sqlmodel::Value;
use mcp_agent_mail_db::timestamps::{micros_to_iso, now_micros};
use mcp_agent_mail_db::{DbConn, QueryAssistance, parse_query_assistance};

use super::messages::{json_tree_line, push_wrapped, scroll_to_show};
use crate::tui_bridge::{ScreenDiagnosticSnapshot, TuiSharedState};
use crate::tui_layout::{DockLayout, DockPosition};
use crate::tui_markdown;
use crate::tui_persist::{
    ScreenFilterPresetStore, configured_console_persist_path,
    load_screen_filter_presets_or_default, save_screen_filter_presets, screen_filter_presets_path,
};
use crate::tui_screens::{
    DeepLinkTarget, HelpEntry, MailScreen, MailScreenMsg, SearchDebounce, SearchMailbox,
};

// ──────────────────────────────────────────────────────────────────────
// Constants
// ──────────────────────────────────────────────────────────────────────

/// Persisted search history kept per mailbox; the most `list_recent_history`
/// ever returns.
const QUERY_HISTORY_KEEP: usize = 500;

fn sanitize_diagnostic_value(value: &str) -> String {
    value
        .replace(['\n', '\r', ';', ','], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Max results to display.
const MAX_RESULTS: usize = 200;

const SEARCH_DOCK_HIDE_HEIGHT_THRESHOLD: u16 = 8;
const SEARCH_STACKED_WIDTH_THRESHOLD: u16 = 60;
const SEARCH_STACKED_MIN_HEIGHT: u16 = 12;
const SEARCH_STACKED_DOCK_RATIO: f32 = 0.38;
const SEARCH_FACET_GAP_THRESHOLD: u16 = 56;
const SEARCH_SPLIT_GAP_THRESHOLD: u16 = 60;
const SEARCH_PRESET_SCREEN_ID: &str = "search";
const UNKNOWN_SENDER_DISPLAY: &str = "[unknown sender]";

/// Max chars for the message snippet shown in the detail pane.
const MAX_SNIPPET_CHARS: usize = 320;
/// Max markdown body lines to inspect when building searchable previews.
const SEARCHABLE_BODY_MAX_LINES: usize = 72;
/// Max markdown body bytes to inspect when building searchable previews.
const SEARCHABLE_BODY_MAX_CHARS: usize = 9_000;
/// Lower caps used when no highlight terms are active (keeps search snappy).
const SEARCHABLE_PREVIEW_MAX_LINES: usize = 24;
const SEARCHABLE_PREVIEW_MAX_CHARS: usize = 2_800;
const CONTEXT_NO_HIT_LINES: usize = 3;
const CONTEXT_HIT_RADIUS_LINES: usize = 2;

/// Hard cap on highlight terms to keep rendering predictable.
const MAX_HIGHLIGHT_TERMS: usize = 8;

/// Shared retention limits for rendered Markdown bodies and composed details.
/// These bound cache-owned storage, not the full result set, active caller
/// Arcs, transient rendering allocations, allocator bookkeeping, or process RSS.
const RENDER_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const RENDER_CACHE_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;
const RENDER_CACHE_MAX_ENTRIES: usize = 512;

/// Minimum title width required before we show a snippet in the results list.
#[allow(dead_code)]
const RESULTS_MIN_TITLE_CHARS: usize = 18;
/// Minimum snippet width required before we show it in the results list.
#[allow(dead_code)]
const RESULTS_MIN_SNIPPET_CHARS: usize = 18;
/// Max chars allocated to the snippet column in the results list.
#[allow(dead_code)]
const RESULTS_MAX_SNIPPET_CHARS_IN_LIST: usize = 60;
/// Separator between title and snippet in the results list.
#[allow(dead_code)]
const RESULTS_SNIPPET_SEP: &str = " | ";

/// The frame of a pane below the query bar. A pane this low has no rows to
/// spare for the padding above and below its content.
fn pane_block(area: Rect) -> Block<'static> {
    let block = Block::bordered();
    if area.height < 8 {
        block.padding(Sides::horizontal(1))
    } else {
        block
    }
}

fn fill_rect(frame: &mut Frame<'_>, area: Rect, bg: PackedRgba) {
    if area.is_empty() {
        return;
    }
    let fg = crate::tui_theme::TuiThemePalette::current().text_primary;
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = frame.buffer.get_mut(x, y) {
                *cell = ftui::Cell::from_char(' ');
                cell.fg = fg;
                cell.bg = bg;
            }
        }
    }
}

fn render_splitter_handle(frame: &mut Frame<'_>, area: Rect, vertical: bool, active: bool) {
    if area.is_empty() {
        return;
    }
    let tp = crate::tui_theme::TuiThemePalette::current();

    // Repaint the whole splitter gap first so prior layout artifacts never
    // remain visible as stray borders across list/detail content.
    let separator_color = crate::tui_theme::lerp_color(tp.panel_bg, tp.panel_border_dim, 0.58);
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = frame.buffer.get_mut(x, y) {
                *cell = ftui::Cell::from_char(' ');
                cell.fg = separator_color;
                cell.bg = tp.panel_bg;
            }
        }
    }
    if active && ((vertical && area.height >= 5) || (!vertical && area.width >= 5)) {
        let x = if vertical {
            area.x.saturating_add(area.width / 2)
        } else {
            area.x.saturating_add(area.width.saturating_sub(1) / 2)
        };
        let y = if vertical {
            area.y.saturating_add(area.height.saturating_sub(1) / 2)
        } else {
            area.y.saturating_add(area.height / 2)
        };
        if let Some(cell) = frame.buffer.get_mut(x, y) {
            *cell = ftui::Cell::from_char('·');
            cell.fg = tp.selection_indicator;
            cell.bg = tp.panel_bg;
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Facet types
// ──────────────────────────────────────────────────────────────────────

/// Which document kinds to include in results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocKindFilter {
    /// Search messages only (default).
    Messages,
    /// Search agents only.
    Agents,
    /// Search projects only.
    Projects,
    /// Search all document types.
    All,
}

impl DocKindFilter {
    const fn label(self) -> &'static str {
        match self {
            Self::Messages => "Messages",
            Self::Agents => "Agents",
            Self::Projects => "Projects",
            Self::All => "All",
        }
    }

    const fn route_value(self) -> &'static str {
        match self {
            Self::Messages => "messages",
            Self::Agents => "agents",
            Self::Projects => "projects",
            Self::All => "all",
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Messages => Self::Agents,
            Self::Agents => Self::Projects,
            Self::Projects => Self::All,
            Self::All => Self::Messages,
        }
    }

    const fn prev(self) -> Self {
        match self {
            Self::Messages => Self::All,
            Self::Agents => Self::Messages,
            Self::Projects => Self::Agents,
            Self::All => Self::Projects,
        }
    }

    const fn doc_kind(self) -> Option<DocKind> {
        match self {
            Self::Messages => Some(DocKind::Message),
            Self::Agents => Some(DocKind::Agent),
            Self::Projects => Some(DocKind::Project),
            Self::All => None,
        }
    }

    fn from_route_value(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "agents" => Self::Agents,
            "projects" => Self::Projects,
            "all" => Self::All,
            _ => Self::Messages,
        }
    }
}

/// Importance filter for messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportanceFilter {
    Any,
    Urgent,
    High,
    Normal,
}

impl ImportanceFilter {
    const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::Urgent => "Urgent",
            Self::High => "High",
            Self::Normal => "Normal",
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Any => Self::Urgent,
            Self::Urgent => Self::High,
            Self::High => Self::Normal,
            Self::Normal => Self::Any,
        }
    }

    const fn importance(self) -> Option<Importance> {
        match self {
            Self::Any => None,
            Self::Urgent => Some(Importance::Urgent),
            Self::High => Some(Importance::High),
            Self::Normal => Some(Importance::Normal),
        }
    }

    fn filter_string(self) -> Option<String> {
        match self {
            Self::Any => None,
            Self::Urgent => Some("urgent".to_string()),
            Self::High => Some("high".to_string()),
            Self::Normal => Some("normal".to_string()),
        }
    }

    fn from_persist(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "urgent" => Self::Urgent,
            "high" => Self::High,
            "normal" => Self::Normal,
            _ => Self::Any,
        }
    }
}

/// Ack-required filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AckFilter {
    Any,
    Required,
    NotRequired,
}

impl AckFilter {
    const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::Required => "Required",
            Self::NotRequired => "Not Required",
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Any => Self::Required,
            Self::Required => Self::NotRequired,
            Self::NotRequired => Self::Any,
        }
    }

    const fn filter_value(self) -> Option<bool> {
        match self {
            Self::Any => None,
            Self::Required => Some(true),
            Self::NotRequired => Some(false),
        }
    }

    fn from_persist(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "required" => Self::Required,
            "not_required" | "notrequired" | "no" => Self::NotRequired,
            _ => Self::Any,
        }
    }
}

/// Sort direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortDirection {
    /// Most recent first (default).
    NewestFirst,
    /// Oldest first.
    OldestFirst,
    /// By relevance score (when searching).
    Relevance,
}

/// Field scope for limiting lexical search to subject, body, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum FieldScope {
    /// Search both subject and body (default behavior).
    #[default]
    SubjectAndBody,
    /// Search subject field only.
    SubjectOnly,
    /// Search body field only.
    BodyOnly,
}

impl FieldScope {
    const fn label(self) -> &'static str {
        match self {
            Self::SubjectAndBody => "Subject+Body",
            Self::SubjectOnly => "Subject Only",
            Self::BodyOnly => "Body Only",
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::SubjectAndBody => Self::SubjectOnly,
            Self::SubjectOnly => Self::BodyOnly,
            Self::BodyOnly => Self::SubjectAndBody,
        }
    }

    const fn prev(self) -> Self {
        match self {
            Self::SubjectAndBody => Self::BodyOnly,
            Self::SubjectOnly => Self::SubjectAndBody,
            Self::BodyOnly => Self::SubjectOnly,
        }
    }

    /// The search service's field scope: every word, on the lexical and the
    /// SQL path alike, must match these fields.
    const fn text_fields(self) -> TextFieldScope {
        match self {
            Self::SubjectAndBody => TextFieldScope::SubjectAndBody,
            Self::SubjectOnly => TextFieldScope::Subject,
            Self::BodyOnly => TextFieldScope::Body,
        }
    }

    fn from_persist(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "subject_only" | "subject" => Self::SubjectOnly,
            "body_only" | "body" => Self::BodyOnly,
            _ => Self::SubjectAndBody,
        }
    }
}

impl SortDirection {
    const fn label(self) -> &'static str {
        match self {
            Self::NewestFirst => "Newest",
            Self::OldestFirst => "Oldest",
            Self::Relevance => "Relevance",
        }
    }

    const fn route_value(self) -> &'static str {
        match self {
            Self::NewestFirst => "newest",
            Self::OldestFirst => "oldest",
            Self::Relevance => "relevance",
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::NewestFirst => Self::OldestFirst,
            Self::OldestFirst => Self::Relevance,
            Self::Relevance => Self::NewestFirst,
        }
    }

    const fn prev(self) -> Self {
        match self {
            Self::NewestFirst => Self::Relevance,
            Self::OldestFirst => Self::NewestFirst,
            Self::Relevance => Self::OldestFirst,
        }
    }

    fn from_route_value(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "oldest" => Self::OldestFirst,
            "relevance" => Self::Relevance,
            _ => Self::NewestFirst,
        }
    }

    /// The search backend's ordering, so Oldest fetches the oldest matches
    /// rather than reversing the newest page.
    const fn ranking(self) -> RankingMode {
        match self {
            Self::NewestFirst => RankingMode::Recency,
            Self::OldestFirst => RankingMode::Oldest,
            Self::Relevance => RankingMode::Relevance,
        }
    }
}

/// Search V3 mode selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SearchModeFilter {
    /// Engine picks the best mode based on query characteristics.
    #[default]
    Auto,
    /// Lexical full-text retrieval.
    Lexical,
    /// Vector similarity search (embeddings).
    Semantic,
    /// Two-tier fusion: lexical + semantic reranking.
    Hybrid,
}

impl SearchModeFilter {
    const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Lexical => "Lexical",
            Self::Semantic => "Semantic",
            Self::Hybrid => "Hybrid",
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Auto => Self::Lexical,
            Self::Lexical => Self::Semantic,
            Self::Semantic => Self::Hybrid,
            Self::Hybrid => Self::Auto,
        }
    }

    const fn prev(self) -> Self {
        match self {
            Self::Auto => Self::Hybrid,
            Self::Lexical => Self::Auto,
            Self::Semantic => Self::Lexical,
            Self::Hybrid => Self::Semantic,
        }
    }

    const fn search_engine(self) -> SearchEngine {
        match self {
            Self::Auto => SearchEngine::Auto,
            Self::Lexical => SearchEngine::Lexical,
            Self::Semantic => SearchEngine::Semantic,
            Self::Hybrid => SearchEngine::Hybrid,
        }
    }

    /// The label the screen shows: an explicit semantic or hybrid choice
    /// names what runs instead when the semantic switch
    /// (`AM_SEARCH_SEMANTIC_ENABLED`) is off or this build lacks the tier.
    fn shown_label(self, semantic_enabled: bool) -> Cow<'static, str> {
        let instead = match self {
            Self::Semantic | Self::Hybrid if !semantic_enabled => Some("lexical"),
            Self::Semantic if !SEMANTIC_TIER_COMPILED => Some("not built"),
            Self::Hybrid if !SEMANTIC_TIER_COMPILED => Some("lexical"),
            _ => None,
        };
        instead.map_or(Cow::Borrowed(self.label()), |runs| {
            Cow::Owned(format!("{} ({runs})", self.label()))
        })
    }

    fn from_persist(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "lexical" => Self::Lexical,
            "semantic" => Self::Semantic,
            "hybrid" => Self::Hybrid,
            _ => Self::Auto,
        }
    }
}

/// Toggle for explain metadata in search results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ExplainToggle {
    /// Do not include explain data (default).
    #[default]
    Off,
    /// Include reason codes and score factors.
    On,
}

impl ExplainToggle {
    const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::On => "On",
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Off => Self::On,
            Self::On => Self::Off,
        }
    }

    const fn is_on(self) -> bool {
        matches!(self, Self::On)
    }

    fn from_persist(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "on" | "true" | "1" => Self::On,
            _ => Self::Off,
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Search result entry
// ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct ResultEntry {
    id: i64,
    doc_kind: DocKind,
    title: String,
    body_preview: String,
    /// Context snippet centered around matched terms for list/detail previews.
    context_snippet: String,
    /// Approximate number of term matches in the searchable body text.
    match_count: usize,
    /// Full message body for markdown preview (messages only).
    full_body: Option<String>,
    /// Pre-rendered markdown body (messages only) to avoid per-frame markdown parsing.
    rendered_body: Option<Text<'static>>,
    score: Option<f64>,
    importance: Option<String>,
    ack_required: Option<bool>,
    created_ts: Option<i64>,
    thread_id: Option<String>,
    from_agent: Option<String>,
    project_id: Option<i64>,
    /// Explain reason codes (populated when explain=on).
    reason_codes: Vec<String>,
    /// Score factor summaries (populated when explain=on).
    score_factors: Vec<mcp_agent_mail_db::search_planner::ScoreFactorSummary>,
}

impl ResultEntry {
    /// The project of this result, or an empty name when the terminal does
    /// not list it.
    fn project_slug(&self, state: &TuiSharedState) -> String {
        self.project_id
            .and_then(|id| {
                state
                    .db_stats_snapshot()?
                    .projects_list
                    .into_iter()
                    .find(|project| project.id == id)
            })
            .map(|project| project.slug)
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchDegradedDiagnostics {
    degraded: bool,
    fallback_mode: Option<String>,
    timeout_stage: Option<String>,
    budget_tier: Option<String>,
    budget_exhausted: Option<bool>,
    remediation_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchExecutionSignature {
    raw_query: String,
    facet_signature: String,
}

type DetailCacheKey = (i64, &'static str, &'static str, u64);

#[derive(Clone, Copy, PartialEq, Eq)]
enum RenderedTextCacheKey {
    Markdown(i64, &'static str),
    Detail(DetailCacheKey),
}

impl RenderedTextCacheKey {
    const fn theme(self) -> &'static str {
        match self {
            Self::Markdown(_, theme) | Self::Detail((_, _, theme, _)) => theme,
        }
    }
}

struct RenderedTextCacheEntry {
    key: RenderedTextCacheKey,
    rendered: Arc<Text<'static>>,
    retained_bytes: usize,
}

/// One fixed-capacity FIFO owns both render layers. A bounded linear lookup
/// avoids an additional hash index and its separately allocated buckets. Hits
/// clone only an Arc; a rejected admission still returns the complete render.
struct RenderedTextCache {
    entries: VecDeque<RenderedTextCacheEntry>,
    retained_bytes: usize,
    theme: Option<&'static str>,
}

impl Default for RenderedTextCache {
    fn default() -> Self {
        let mut cache = Self {
            entries: VecDeque::with_capacity(RENDER_CACHE_MAX_ENTRIES),
            retained_bytes: 0,
            theme: None,
        };
        cache.retained_bytes = cache.metadata_bytes();
        cache
    }
}

impl RenderedTextCache {
    fn metadata_bytes(&self) -> usize {
        size_of::<Self>() + self.entries.capacity() * size_of::<RenderedTextCacheEntry>()
    }

    fn select_theme(&mut self, theme: &'static str) {
        if self.theme != Some(theme) {
            self.entries.clear();
            self.retained_bytes = self.metadata_bytes();
            self.theme = Some(theme);
        }
    }

    fn get(&mut self, key: RenderedTextCacheKey) -> Option<Arc<Text<'static>>> {
        self.select_theme(key.theme());
        self.entries
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| Arc::clone(&entry.rendered))
    }

    fn insert(&mut self, key: RenderedTextCacheKey, text: Text<'static>) -> Arc<Text<'static>> {
        self.select_theme(key.theme());
        let (text, retained_bytes) = account_rendered_text(text);
        let rendered = Arc::new(text);
        let Some(retained_bytes) = retained_bytes else {
            return rendered;
        };

        if let Some(index) = self.entries.iter().position(|entry| entry.key == key)
            && let Some(previous) = self.entries.remove(index)
        {
            self.retained_bytes -= previous.retained_bytes;
        }
        while self.entries.len() >= RENDER_CACHE_MAX_ENTRIES
            || self.retained_bytes > RENDER_CACHE_MAX_BYTES - retained_bytes
        {
            let Some(oldest) = self.entries.pop_front() else {
                return rendered;
            };
            self.retained_bytes -= oldest.retained_bytes;
        }
        self.retained_bytes += retained_bytes;
        self.entries.push_back(RenderedTextCacheEntry {
            key,
            rendered: Arc::clone(&rendered),
            retained_bytes,
        });
        rendered
    }

    fn discard_details(&mut self) {
        let mut released = 0;
        self.entries.retain(|entry| {
            if matches!(entry.key, RenderedTextCacheKey::Detail(_)) {
                released += entry.retained_bytes;
                false
            } else {
                true
            }
        });
        self.retained_bytes -= released;
    }
}

#[expect(
    clippy::ptr_arg,
    reason = "Ownership and String capacity determine retained allocation; &str erases both facts."
)]
fn owned_span_string_capacity(value: &Cow<'_, str>) -> usize {
    match value {
        Cow::Borrowed(_) => 0,
        Cow::Owned(value) => value.capacity(),
    }
}

fn retained_span_bytes(
    spans: &[Span<'static>],
    capacity: usize,
    available: usize,
) -> Option<usize> {
    let mut bytes = capacity.checked_mul(size_of::<Span<'static>>())?;
    if bytes > available {
        return None;
    }
    for span in spans {
        bytes = bytes.checked_add(owned_span_string_capacity(&span.content))?;
        bytes = bytes.checked_add(span.link.as_ref().map_or(0, owned_span_string_capacity))?;
        if bytes > available {
            return None;
        }
    }
    Some(bytes)
}

fn account_rendered_text(text: Text<'static>) -> (Text<'static>, Option<usize>) {
    // ftui-text 0.7 owns private Vecs in Text and Line. Its consuming iterators
    // expose Vec::IntoIter; collecting that iterator and passing the resulting
    // owned Vec to from_lines/from_spans preserve its allocation. Measure those
    // actual capacities rather than text lengths or private-buffer estimates.
    // Revisit this ownership roundtrip when changing the pinned ftui version.
    let mut lines: Vec<Line<'static>> = text.into_iter().collect();
    let arc_bytes = size_of::<Text<'static>>() + 2 * size_of::<usize>();
    let Some(mut bytes) = lines
        .capacity()
        .checked_mul(size_of::<Line<'static>>())
        .and_then(|line_bytes| line_bytes.checked_add(arc_bytes))
        .filter(|bytes| *bytes <= RENDER_CACHE_MAX_ENTRY_BYTES)
    else {
        return (Text::from_lines(lines), None);
    };
    let mut admitted = true;
    for line in &mut lines {
        let spans: Vec<Span<'static>> = std::mem::take(line).into_iter().collect();
        let line_bytes = retained_span_bytes(
            &spans,
            spans.capacity(),
            RENDER_CACHE_MAX_ENTRY_BYTES - bytes,
        );
        *line = Line::from_spans(spans);
        let Some(line_bytes) = line_bytes else {
            admitted = false;
            break;
        };
        bytes += line_bytes;
    }
    // Oversized content is moved back intact. Only the bounded prefix needed
    // to refuse admission was inspected; full-body display remains unchanged.
    (Text::from_lines(lines), admitted.then_some(bytes))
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

fn derive_tui_degraded_diagnostics(
    explain: Option<&mcp_agent_mail_db::search_planner::QueryExplain>,
    _selected_mode: SearchModeFilter,
) -> Option<SearchDegradedDiagnostics> {
    let mut diagnostics = SearchDegradedDiagnostics {
        degraded: false,
        fallback_mode: None,
        timeout_stage: None,
        budget_tier: None,
        budget_exhausted: None,
        remediation_hint: None,
    };

    if let Some(explain) = explain {
        if let Some(outcome) = explain_facet_value(explain, "rerank_outcome") {
            if let Some(tier) = outcome.strip_prefix("skipped_by_budget_governor_") {
                diagnostics.degraded = true;
                diagnostics
                    .fallback_mode
                    .get_or_insert_with(|| "hybrid_budget_governor".to_string());
                diagnostics.budget_tier = Some(tier.to_string());
                diagnostics.budget_exhausted = Some(tier.eq_ignore_ascii_case("critical"));
                diagnostics.remediation_hint.get_or_insert_with(|| {
                    "Budget pressure detected; lower limit or narrow filters.".to_string()
                });
            } else if outcome.to_lowercase().contains("timeout") {
                diagnostics.degraded = true;
                diagnostics
                    .fallback_mode
                    .get_or_insert_with(|| "rerank_timeout".to_string());
                diagnostics.timeout_stage = Some("rerank".to_string());
                diagnostics.remediation_hint.get_or_insert_with(|| {
                    "Rerank timed out; retry with tighter query scope.".to_string()
                });
            }
        }

        if let Some(stage) = explain_facet_value(explain, "timeout_stage") {
            diagnostics.degraded = true;
            diagnostics.timeout_stage = Some(stage.to_string());
            diagnostics.remediation_hint.get_or_insert_with(|| {
                "A search stage timed out; narrow query scope and retry.".to_string()
            });
        }
    }

    if diagnostics.degraded {
        Some(diagnostics)
    } else {
        None
    }
}

/// Wrapper for `VirtualizedList` rendering of search results.
#[derive(Debug, Clone)]
struct SearchResultRow {
    entry: ResultEntry,
    /// Lowercased positive needles cached once per result refresh.
    highlight_needles: Arc<Vec<String>>,
    /// Sort direction for displaying score or date.
    sort_direction: SortDirection,
}

impl RenderItem for SearchResultRow {
    #[allow(clippy::too_many_lines)]
    fn render(&self, area: Rect, frame: &mut Frame, selected: bool, _skip_rows: u16) {
        use ftui::widgets::Widget;

        if area.height == 0 || area.width < 10 {
            return;
        }

        let w = area.width as usize;

        // Marker for selected row
        let marker = if selected {
            crate::tui_theme::SELECTION_PREFIX
        } else {
            crate::tui_theme::SELECTION_PREFIX_EMPTY
        };
        let tp = crate::tui_theme::TuiThemePalette::current();
        let cursor_style = Style::default()
            .fg(tp.selection_fg)
            .bg(tp.selection_bg)
            .bold();

        let meta_style = crate::tui_theme::text_meta(&tp);
        let accent_style = crate::tui_theme::text_accent(&tp);
        let warning_style = crate::tui_theme::text_warning(&tp);
        let primary_style = crate::tui_theme::text_primary(&tp);

        // Doc type badge with semantic color
        let (type_badge, type_style) = match self.entry.doc_kind {
            DocKind::Message => ("M", primary_style),
            DocKind::Agent => ("A", accent_style),
            DocKind::Project => ("P", meta_style),
            DocKind::Thread => ("T", meta_style),
        };

        // Importance badge with severity color
        let (imp_badge, imp_style) = match self.entry.importance.as_deref() {
            Some("urgent") => ("!!", crate::tui_theme::text_critical(&tp)),
            Some("high") => ("! ", warning_style),
            _ => ("  ", meta_style),
        };

        // Score or date prefix
        let meta_text = if self.sort_direction == SortDirection::Relevance {
            self.entry
                .score
                .map_or_else(|| "      ".to_string(), |s| format!("{s:>5.2} "))
        } else {
            self.entry.created_ts.map_or_else(
                || "        ".to_string(),
                |ts| {
                    let iso = mcp_agent_mail_db::timestamps::micros_to_iso(ts);
                    if iso.len() >= 16 {
                        format!("{} ", &iso[5..16])
                    } else {
                        format!("{iso:>11} ")
                    }
                },
            )
        };

        // Build prefix with styled spans
        let mut spans: Vec<Span<'static>> = Vec::new();
        spans.push(Span::raw(marker.to_string()));
        spans.push(Span::styled(format!("[{type_badge}]"), type_style));
        spans.push(Span::styled(imp_badge.to_string(), imp_style));
        spans.push(Span::styled(meta_text, meta_style));

        if self.entry.match_count > 0 && self.entry.doc_kind == DocKind::Message {
            spans.push(Span::styled(
                format!("x{} ", self.entry.match_count),
                crate::tui_theme::text_meta(&tp),
            ));
        }

        let prefix_len = spans
            .iter()
            .map(|s| ftui::text::display_width(s.as_str()))
            .sum::<usize>();
        let remaining = w.saturating_sub(prefix_len);
        let title = truncate_display_width(&self.entry.title, remaining);

        // Title with optional highlighting
        let highlight_style = Style::default().fg(RESULT_CURSOR_FG()).bold();

        let highlight_enabled = selected && !self.highlight_needles.is_empty();
        if highlight_enabled {
            spans.extend(highlight_spans_with_needles(
                &title,
                &self.highlight_needles,
                Some(primary_style),
                highlight_style,
            ));
        } else {
            spans.push(Span::styled(title, primary_style));
        }

        let mut lines = vec![Line::from_spans(spans)];
        let snippet_source = if self.entry.context_snippet.is_empty() {
            self.entry.body_preview.as_str()
        } else {
            self.entry.context_snippet.as_str()
        };
        let show_context_line = area.height > 1
            && self.entry.doc_kind == DocKind::Message
            && !snippet_source.is_empty();
        if show_context_line {
            let max_context_lines = usize::from(area.height.saturating_sub(1)).clamp(1, 3);
            let mut context_segments = snippet_source
                .split(" ⟫ ")
                .map(str::trim)
                .filter(|segment| !segment.is_empty())
                .peekable();
            let highlight_context = highlight_enabled;
            if context_segments.peek().is_none() {
                let context_prefix = "  ↳ ";
                let snippet_width = w.saturating_sub(ftui::text::display_width(context_prefix));
                let snippet = truncate_display_width(snippet_source, snippet_width);
                let mut context_spans = Vec::with_capacity(2);
                context_spans.push(Span::styled(context_prefix, meta_style));
                if highlight_context {
                    context_spans.extend(highlight_spans_with_needles(
                        &snippet,
                        &self.highlight_needles,
                        Some(crate::tui_theme::text_hint(&tp)),
                        highlight_style,
                    ));
                } else {
                    context_spans.push(Span::styled(snippet, crate::tui_theme::text_hint(&tp)));
                }
                lines.push(Line::from_spans(context_spans));
            } else {
                let mut rendered = 0usize;
                while rendered < max_context_lines {
                    let Some(segment) = context_segments.next() else {
                        break;
                    };
                    let context_prefix = if rendered == 0 { "  ↳ " } else { "    " };
                    let snippet_width = w.saturating_sub(ftui::text::display_width(context_prefix));
                    let snippet = truncate_display_width(segment, snippet_width);
                    let mut context_spans = Vec::with_capacity(2);
                    context_spans.push(Span::styled(context_prefix, meta_style));
                    if highlight_context {
                        context_spans.extend(highlight_spans_with_needles(
                            &snippet,
                            &self.highlight_needles,
                            Some(crate::tui_theme::text_hint(&tp)),
                            highlight_style,
                        ));
                    } else {
                        context_spans.push(Span::styled(snippet, crate::tui_theme::text_hint(&tp)));
                    }
                    lines.push(Line::from_spans(context_spans));
                    rendered += 1;
                }
                if context_segments.next().is_some() && lines.len() < usize::from(area.height) {
                    lines.push(Line::from_spans([Span::styled(
                        "    …",
                        crate::tui_theme::text_hint(&tp),
                    )]));
                }
            }
        }

        let mut para =
            ftui::widgets::paragraph::Paragraph::new(ftui::text::Text::from_lines(lines));
        if selected {
            para = para.style(cursor_style);
        } else {
            para = para.style(primary_style);
        }
        para.render(area, frame);
    }

    fn height(&self) -> u16 {
        if self.entry.doc_kind == DocKind::Message
            && (!self.entry.context_snippet.is_empty() || !self.entry.body_preview.is_empty())
        {
            3
        } else {
            1
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Query highlighting + snippet extraction
// ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryTermKind {
    Word,
    Phrase,
    Prefix,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueryTerm {
    text: String,
    kind: QueryTermKind,
    negated: bool,
}

fn clean_token(token: &str) -> String {
    token
        .trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.' | '/' | '*')
        })
        .to_string()
}

fn extract_query_terms(raw: &str) -> Vec<QueryTerm> {
    let mut terms: Vec<QueryTerm> = Vec::new();
    let mut chars = raw.chars().peekable();
    let mut negate_next = false;

    while let Some(ch) = chars.peek().copied() {
        if ch.is_whitespace() {
            let _ = chars.next();
            continue;
        }

        // Quoted phrase
        if ch == '"' {
            let _ = chars.next();
            let mut phrase = String::new();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                phrase.push(c);
            }
            let phrase = phrase.trim();
            if phrase.len() >= 2 {
                terms.push(QueryTerm {
                    text: phrase.to_string(),
                    kind: QueryTermKind::Phrase,
                    negated: std::mem::take(&mut negate_next),
                });
            }
            if terms.len() >= MAX_HIGHLIGHT_TERMS {
                break;
            }
            continue;
        }

        // Unquoted token
        let mut token = String::new();
        while let Some(c) = chars.peek().copied() {
            if c.is_whitespace() {
                break;
            }
            token.push(c);
            let _ = chars.next();
        }

        let token = clean_token(&token);
        if token.is_empty() {
            continue;
        }

        match token.to_ascii_uppercase().as_str() {
            "AND" | "OR" | "NEAR" => continue,
            "NOT" => {
                negate_next = true;
                continue;
            }
            _ => {}
        }

        let (kind, text) = if let Some(stripped) = token.strip_suffix('*') {
            if stripped.len() >= 2 {
                (QueryTermKind::Prefix, stripped.to_string())
            } else {
                continue;
            }
        } else if token.len() >= 2 {
            (QueryTermKind::Word, token)
        } else {
            continue;
        };

        terms.push(QueryTerm {
            text,
            kind,
            negated: std::mem::take(&mut negate_next),
        });
        if terms.len() >= MAX_HIGHLIGHT_TERMS {
            break;
        }
    }

    terms
}

fn build_highlight_needles(terms: &[QueryTerm]) -> Vec<String> {
    terms
        .iter()
        .filter(|t| !t.negated)
        .map(|t| t.text.to_lowercase())
        .filter(|t| t.len() >= 2)
        .take(MAX_HIGHLIGHT_TERMS)
        .collect()
}

fn clamp_to_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn extract_snippet(text: &str, needles: &[String], max_chars: usize) -> String {
    let mut best_pos: Option<usize> = None;
    let mut best_len: usize = 0;

    if !needles.is_empty() {
        let hay = text.to_lowercase();
        for needle in needles {
            if let Some(pos) = hay.find(needle.as_str())
                && (best_pos.is_none() || pos < best_pos.unwrap_or(usize::MAX))
            {
                best_pos = Some(pos);
                best_len = needle.len();
            }
        }
    }

    let Some(pos) = best_pos else {
        return truncate_str(text.trim(), max_chars);
    };

    // Byte-based window with UTF-8 boundary clamping.
    let context = max_chars / 2;
    let start = clamp_to_char_boundary(text, pos.saturating_sub(context));
    let end = clamp_to_char_boundary(text, (pos + best_len + context).min(text.len()));
    let slice = text[start..end].trim();

    let mut snippet = String::new();
    if start > 0 {
        snippet.push('\u{2026}');
    }
    snippet.push_str(slice);
    if end < text.len() {
        snippet.push('\u{2026}');
    }

    truncate_str(&snippet, max_chars)
}

fn highlight_spans(
    text: &str,
    terms: &[QueryTerm],
    base_style: Option<Style>,
    highlight_style: Style,
) -> Vec<Span<'static>> {
    let needles = build_highlight_needles(terms);
    highlight_spans_with_needles(text, &needles, base_style, highlight_style)
}

fn highlight_spans_with_needles(
    text: &str,
    needles: &[String],
    base_style: Option<Style>,
    highlight_style: Style,
) -> Vec<Span<'static>> {
    if needles.is_empty() {
        return vec![base_style.map_or_else(
            || Span::raw(text.to_string()),
            |style| Span::styled(text.to_string(), style),
        )];
    }

    let hay = text.to_lowercase();
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut i = 0usize;
    while i < text.len() {
        let mut best: Option<(usize, usize)> = None;
        for needle in needles {
            if let Some(rel) = hay[i..].find(needle.as_str()) {
                let start = i + rel;
                let end = start + needle.len();
                best = match best {
                    None => Some((start, end)),
                    Some((bs, be)) => {
                        if start < bs || (start == bs && (end - start) > (be - bs)) {
                            Some((start, end))
                        } else {
                            Some((bs, be))
                        }
                    }
                };
            }
        }

        let Some((start, end)) = best else {
            out.push(base_style.map_or_else(
                || Span::raw(text[i..].to_string()),
                |style| Span::styled(text[i..].to_string(), style),
            ));
            break;
        };

        if start > i {
            out.push(base_style.map_or_else(
                || Span::raw(text[i..start].to_string()),
                |style| Span::styled(text[i..start].to_string(), style),
            ));
        }
        if end > start {
            out.push(Span::styled(text[start..end].to_string(), highlight_style));
        }
        i = end;
    }

    out
}

// ──────────────────────────────────────────────────────────────────────
// Focus state
// ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    QueryBar,
    FacetRail,
    ResultList,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailViewMode {
    Markdown,
    JsonTree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresetDialogMode {
    None,
    Save,
    Load,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavePresetField {
    Name,
    Description,
}

impl SavePresetField {
    const fn next(self) -> Self {
        match self {
            Self::Name => Self::Description,
            Self::Description => Self::Name,
        }
    }
}

/// A row of the Load dialog: a preset saved on this screen, or a mailbox
/// recipe (the web UI's saved search) that has no preset of the same name.
#[derive(Debug, Clone)]
enum LoadDialogEntry {
    Preset(String),
    Recipe(SearchRecipe),
}

impl LoadDialogEntry {
    fn label(&self) -> String {
        match self {
            Self::Preset(name) => name.clone(),
            Self::Recipe(recipe) => format!("{} (saved search)", recipe.name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DockDragState {
    Idle,
    Dragging,
}

/// Which facet is currently highlighted in the rail, from top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FacetSlot {
    Scope,
    DocKind,
    SearchMode,
    Importance,
    AckStatus,
    SortOrder,
    FieldScope,
    Explain,
}

impl FacetSlot {
    /// The rail is drawn in this order; keyboard, wheel and mouse follow it.
    const RAIL: [Self; 8] = [
        Self::Scope,
        Self::DocKind,
        Self::SearchMode,
        Self::Importance,
        Self::AckStatus,
        Self::SortOrder,
        Self::FieldScope,
        Self::Explain,
    ];

    const fn next(self) -> Self {
        Self::RAIL[(self as usize + 1) % Self::RAIL.len()]
    }

    const fn prev(self) -> Self {
        Self::RAIL[(self as usize + Self::RAIL.len() - 1) % Self::RAIL.len()]
    }
}

// ──────────────────────────────────────────────────────────────────────
// SearchCockpitScreen
// ──────────────────────────────────────────────────────────────────────

/// Unified search cockpit with query bar, facet rail, and results.
#[allow(clippy::struct_excessive_bools)]
pub struct SearchCockpitScreen {
    // Query input
    query_input: TextInput,

    // Facet state
    scope_mode: ScopeMode,
    /// The project a Project or Product scope is pinned to: the selected
    /// result's project when the Scope facet last changed.
    scope_project: Option<i64>,
    /// The project a followed link names, until the next search looks up its
    /// row and pins the scope to it.
    linked_scope: Option<String>,
    /// Project slug or product name the last search scoped to, for labels.
    scope_label: Option<String>,
    doc_kind_filter: DocKindFilter,
    importance_filter: ImportanceFilter,
    ack_filter: AckFilter,
    sort_direction: SortDirection,
    field_scope: FieldScope,
    search_mode: SearchModeFilter,
    /// The search service's semantic switch, read once at startup as it is.
    semantic_enabled: bool,
    explain_toggle: ExplainToggle,
    thread_filter: Option<String>,
    highlight_terms: Vec<QueryTerm>,

    // Results
    results: Vec<ResultEntry>,
    result_rows: Vec<SearchResultRow>,
    cursor: usize,
    detail_scroll: Cell<usize>,
    last_detail_max_scroll: Cell<usize>,
    wrapped_detail: RefCell<Option<WrappedDetail>>,
    detail_view_mode: Cell<DetailViewMode>,
    total_sql_rows: usize,

    // Focus
    focus: Focus,
    active_facet: FacetSlot,
    query_help_visible: bool,
    /// Query Lab panel visible (toggled by `L`). Hidden by default for
    /// progressive disclosure — power users can reveal debug state.
    query_lab_visible: bool,

    // Search state
    mailbox: Option<SearchMailbox>,
    /// Where the mailbox was last opened, or tried to be.
    tried_source: crate::TerminalMailbox,
    metadata_database_url: String,
    db_conn_attempted: bool,
    db_context_unavailable: bool,
    last_query: String,
    last_error: Option<String>,
    query_assistance: Option<QueryAssistance>,
    /// Zero-result recovery guidance (populated when results are empty).
    guidance: Option<ZeroResultGuidance>,
    /// Derived degraded-mode diagnostics for the most recent message query.
    last_diagnostics: Option<SearchDegradedDiagnostics>,
    /// Most recent search execution time in milliseconds.
    last_search_ms: Option<u32>,
    /// Number of search executions for the current screen instance.
    search_exec_count: u64,
    /// Number of times the facet signature changed between executions.
    facet_rebuild_count: u64,
    /// Last facet signature observed at execution time.
    last_facet_signature: String,
    /// Last search signature that successfully populated the result surface.
    last_loaded_search_signature: Option<SearchExecutionSignature>,
    /// Detail-cache generation; increments only when detail context changes.
    detail_cache_generation: u64,
    /// Last signature used to derive `detail_cache_generation`.
    last_detail_cache_signature: String,
    /// Counter of markdown renders performed on cache misses.
    preview_markdown_render_count: Cell<u64>,
    search_debounce: SearchDebounce,
    search_dirty: bool,

    // Recipes and history
    saved_recipes: Vec<SearchRecipe>,
    query_history: Vec<QueryHistoryEntry>,
    history_cursor: Option<usize>,
    recipes_loaded: bool,

    /// Synthetic event for the focused search result (palette quick actions).
    focused_synthetic: Option<crate::tui_events::MailEvent>,

    /// `VirtualizedList` state for efficient rendering of search results.
    list_state: RefCell<VirtualizedListState>,
    /// Resizable results/detail layout.
    dock: DockLayout,
    /// Current drag state while resizing split.
    dock_drag: DockDragState,
    /// Last rendered query bar area.
    last_query_area: Cell<Rect>,
    /// Last rendered full screen area.
    last_screen_area: Cell<Rect>,
    /// Last rendered facet area.
    last_facet_area: Cell<Rect>,
    /// Last rendered results area.
    last_results_area: Cell<Rect>,
    /// The rows of `last_results_area` that show hits, one hit per row.
    last_list_area: Cell<Rect>,
    /// Last rendered detail area.
    last_detail_area: Cell<Rect>,
    /// Last split area (results + detail), used for border hit-testing.
    last_split_area: Cell<Rect>,
    /// Markdown and detail renders share one entry and retained-byte budget.
    rendered_cache: RefCell<RenderedTextCache>,
    /// Last-seen data generation snapshot for dirty-state gating.
    last_data_gen: super::DataGeneration,
    /// Per-selection collapsible JSON tree interaction state.
    json_tree_state: RefCell<crate::tui_markdown::JsonTreeViewState>,
    /// On-disk path for persisted screen filter presets.
    filter_presets_path: PathBuf,
    /// Preset store loaded from `filter_presets_path`.
    filter_presets: ScreenFilterPresetStore,
    /// Active preset dialog mode (save/load/none).
    preset_dialog_mode: PresetDialogMode,
    /// Save dialog field focus.
    save_preset_field: SavePresetField,
    /// Save dialog: preset name input buffer.
    save_preset_name: String,
    /// Save dialog: optional description input buffer.
    save_preset_description: String,
    /// Load dialog selected preset row.
    load_preset_cursor: usize,
}

impl SearchCockpitScreen {
    #[must_use]
    pub fn new() -> Self {
        let filter_presets_path = {
            let console_path = configured_console_persist_path();
            screen_filter_presets_path(&console_path)
        };
        let filter_presets = load_screen_filter_presets_or_default(&filter_presets_path);
        Self {
            query_input: TextInput::new()
                .with_placeholder("Search across messages, agents, projects... (/ to focus)")
                .with_focused(false),
            scope_mode: ScopeMode::Global,
            scope_project: None,
            linked_scope: None,
            scope_label: None,
            doc_kind_filter: DocKindFilter::Messages,
            importance_filter: ImportanceFilter::Any,
            ack_filter: AckFilter::Any,
            sort_direction: SortDirection::NewestFirst,
            field_scope: FieldScope::default(),
            search_mode: SearchModeFilter::default(),
            semantic_enabled: mcp_agent_mail_core::Config::get()
                .search_rollout
                .semantic_enabled,
            explain_toggle: ExplainToggle::default(),
            thread_filter: None,
            highlight_terms: Vec::new(),
            results: Vec::new(),
            result_rows: Vec::new(),
            cursor: 0,
            detail_scroll: Cell::new(0),
            last_detail_max_scroll: Cell::new(0),
            wrapped_detail: RefCell::new(None),
            detail_view_mode: Cell::new(DetailViewMode::Markdown),
            total_sql_rows: 0,
            focus: Focus::ResultList,
            active_facet: FacetSlot::DocKind,
            query_help_visible: false,
            query_lab_visible: false,
            mailbox: None,
            tried_source: crate::TerminalMailbox::Unreadable,
            metadata_database_url: String::new(),
            db_conn_attempted: false,
            db_context_unavailable: false,
            last_query: String::new(),
            last_error: None,
            query_assistance: None,
            guidance: None,
            last_diagnostics: None,
            last_search_ms: None,
            search_exec_count: 0,
            facet_rebuild_count: 0,
            last_facet_signature: String::new(),
            last_loaded_search_signature: None,
            detail_cache_generation: 0,
            last_detail_cache_signature: String::new(),
            preview_markdown_render_count: Cell::new(0),
            search_debounce: SearchDebounce::default(),
            search_dirty: true,
            saved_recipes: Vec::new(),
            query_history: Vec::new(),
            history_cursor: None,
            recipes_loaded: false,
            focused_synthetic: None,
            list_state: RefCell::new(VirtualizedListState::default()),
            dock: DockLayout::right_40(),
            dock_drag: DockDragState::Idle,
            last_query_area: Cell::new(Rect::new(0, 0, 0, 0)),
            last_screen_area: Cell::new(Rect::new(0, 0, 0, 0)),
            last_facet_area: Cell::new(Rect::new(0, 0, 0, 0)),
            last_results_area: Cell::new(Rect::new(0, 0, 0, 0)),
            last_list_area: Cell::new(Rect::new(0, 0, 0, 0)),
            last_detail_area: Cell::new(Rect::new(0, 0, 0, 0)),
            last_split_area: Cell::new(Rect::new(0, 0, 0, 0)),
            rendered_cache: RefCell::new(RenderedTextCache::default()),
            last_data_gen: super::DataGeneration::stale(),
            json_tree_state: RefCell::new(crate::tui_markdown::JsonTreeViewState::default()),
            filter_presets_path,
            filter_presets,
            preset_dialog_mode: PresetDialogMode::None,
            save_preset_field: SavePresetField::Name,
            save_preset_name: String::new(),
            save_preset_description: String::new(),
            load_preset_cursor: 0,
        }
    }

    /// Sync the `VirtualizedListState` with our cursor position.
    fn sync_list_state(&self) {
        let mut state = self.list_state.borrow_mut();
        if self.results.is_empty() {
            state.select(None);
        } else {
            state.select(Some(self.cursor));
        }
    }

    fn toggle_detail_view_mode(&self) {
        match self.detail_view_mode.get() {
            DetailViewMode::Markdown => {
                let Some(entry) = self.results.get(self.cursor) else {
                    return;
                };
                let Some(body) = entry.full_body.as_deref() else {
                    return;
                };
                if self.json_tree_state.borrow_mut().sync_body(body) {
                    self.detail_view_mode.set(DetailViewMode::JsonTree);
                    self.detail_scroll.set(0);
                }
            }
            DetailViewMode::JsonTree => {
                self.detail_view_mode.set(DetailViewMode::Markdown);
                self.detail_scroll.set(0);
            }
        }
    }

    fn handle_json_tree_navigation(&self, key: &ftui::KeyEvent) -> bool {
        if self.detail_view_mode.get() != DetailViewMode::JsonTree {
            return false;
        }

        let Some(entry) = self.results.get(self.cursor) else {
            self.detail_view_mode.set(DetailViewMode::Markdown);
            self.detail_scroll.set(0);
            return false;
        };
        let Some(body) = entry.full_body.as_deref() else {
            self.detail_view_mode.set(DetailViewMode::Markdown);
            self.detail_scroll.set(0);
            return false;
        };
        if !self.json_tree_state.borrow_mut().sync_body(body) {
            self.detail_view_mode.set(DetailViewMode::Markdown);
            self.detail_scroll.set(0);
            return false;
        }

        let mut handled = true;
        match key.code {
            KeyCode::Char('J') => self.toggle_detail_view_mode(),
            KeyCode::Char('j') | KeyCode::Down => {
                self.json_tree_state.borrow_mut().move_cursor_by(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.json_tree_state.borrow_mut().move_cursor_by(-1);
            }
            KeyCode::Char('d') | KeyCode::PageDown => {
                self.json_tree_state.borrow_mut().move_cursor_by(8);
            }
            KeyCode::Char('u') | KeyCode::PageUp => {
                self.json_tree_state.borrow_mut().move_cursor_by(-8);
            }
            KeyCode::Home => {
                self.json_tree_state.borrow_mut().move_cursor_by(isize::MIN);
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.json_tree_state.borrow_mut().move_cursor_by(isize::MAX);
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let _ = self.json_tree_state.borrow_mut().toggle_selected();
            }
            KeyCode::Left => {
                let rows = self.json_tree_state.borrow().rows();
                if let Some(row) = rows.get(self.json_tree_state.borrow().cursor())
                    && row.expandable
                    && row.expanded
                {
                    let _ = self.json_tree_state.borrow_mut().toggle_selected();
                }
            }
            KeyCode::Right => {
                let rows = self.json_tree_state.borrow().rows();
                if let Some(row) = rows.get(self.json_tree_state.borrow().cursor())
                    && row.expandable
                    && !row.expanded
                {
                    let _ = self.json_tree_state.borrow_mut().toggle_selected();
                }
            }
            _ => handled = false,
        }

        if handled && self.detail_view_mode.get() == DetailViewMode::JsonTree {
            self.json_tree_state.borrow_mut().clamp_cursor();
        }
        handled
    }

    fn preset_names(&self) -> Vec<String> {
        self.filter_presets.list_names(SEARCH_PRESET_SCREEN_ID)
    }

    fn load_dialog_entries(&self) -> Vec<LoadDialogEntry> {
        let presets = self.preset_names();
        let recipes = self
            .saved_recipes
            .iter()
            .filter(|recipe| !presets.contains(&recipe.name))
            .cloned()
            .map(LoadDialogEntry::Recipe)
            .collect::<Vec<_>>();
        presets
            .into_iter()
            .map(LoadDialogEntry::Preset)
            .chain(recipes)
            .collect()
    }

    fn persist_filter_presets(&self) {
        if let Err(err) =
            save_screen_filter_presets(&self.filter_presets_path, &self.filter_presets)
        {
            tracing::warn!(
                "search: failed to save presets to {}: {err}",
                self.filter_presets_path.display()
            );
        }
    }

    fn current_preset_values(&self) -> BTreeMap<String, String> {
        let mut values = BTreeMap::new();
        values.insert("query".to_string(), self.query_input.value().to_string());
        values.insert(
            "scope_mode".to_string(),
            self.scope_mode.as_str().to_string(),
        );
        if let Some(project) = self.pinned_scope_project() {
            values.insert("scope_project".to_string(), project.to_string());
        }
        values.insert(
            "doc_kind_filter".to_string(),
            self.doc_kind_filter.route_value().to_string(),
        );
        values.insert(
            "importance_filter".to_string(),
            self.importance_filter
                .filter_string()
                .unwrap_or_else(|| "any".to_string()),
        );
        values.insert(
            "ack_filter".to_string(),
            match self.ack_filter {
                AckFilter::Any => "any".to_string(),
                AckFilter::Required => "required".to_string(),
                AckFilter::NotRequired => "not_required".to_string(),
            },
        );
        values.insert(
            "sort_direction".to_string(),
            self.sort_direction.route_value().to_string(),
        );
        values.insert(
            "field_scope".to_string(),
            match self.field_scope {
                FieldScope::SubjectAndBody => "subject_and_body".to_string(),
                FieldScope::SubjectOnly => "subject_only".to_string(),
                FieldScope::BodyOnly => "body_only".to_string(),
            },
        );
        values.insert(
            "search_mode".to_string(),
            match self.search_mode {
                SearchModeFilter::Auto => "auto".to_string(),
                SearchModeFilter::Lexical => "lexical".to_string(),
                SearchModeFilter::Semantic => "semantic".to_string(),
                SearchModeFilter::Hybrid => "hybrid".to_string(),
            },
        );
        values.insert(
            "explain_toggle".to_string(),
            if self.explain_toggle.is_on() {
                "on".to_string()
            } else {
                "off".to_string()
            },
        );
        if let Some(thread_id) = self.thread_filter.as_ref().filter(|v| !v.trim().is_empty()) {
            values.insert("thread_filter".to_string(), thread_id.clone());
        }
        values
    }

    fn save_named_preset(&mut self, name: &str, description: Option<String>) -> bool {
        let name = name.trim();
        if name.is_empty() {
            return false;
        }
        let description = description.filter(|d| !d.trim().is_empty());
        self.filter_presets.upsert(
            SEARCH_PRESET_SCREEN_ID.to_string(),
            name.to_string(),
            description.clone(),
            self.current_preset_values(),
        );
        self.persist_filter_presets();
        // The mailbox's recipes are the web UI's saved searches: mirror the
        // preset there so it is one click away in the browser too.
        self.save_current_as_recipe(name, description.as_deref().unwrap_or_default());
        true
    }

    fn apply_preset_values(&mut self, values: &BTreeMap<String, String>) {
        if let Some(query) = values.get("query") {
            self.set_query_text(query);
        }
        if let Some(scope) = values.get("scope_mode") {
            self.scope_mode = ScopeMode::from_str_lossy(scope);
        }
        if let Some(project) = values.get("scope_project").and_then(|p| p.parse().ok()) {
            self.scope_project = Some(project);
        }
        self.scope_label = None;
        self.linked_scope = None;
        if let Some(doc) = values.get("doc_kind_filter") {
            self.doc_kind_filter = DocKindFilter::from_route_value(doc);
        }
        if let Some(importance) = values.get("importance_filter") {
            self.importance_filter = ImportanceFilter::from_persist(importance);
        }
        if let Some(ack) = values.get("ack_filter") {
            self.ack_filter = AckFilter::from_persist(ack);
        }
        if let Some(sort) = values.get("sort_direction") {
            self.sort_direction = SortDirection::from_route_value(sort);
        }
        if let Some(field) = values.get("field_scope") {
            self.field_scope = FieldScope::from_persist(field);
        }
        if let Some(mode) = values.get("search_mode") {
            self.search_mode = SearchModeFilter::from_persist(mode);
        }
        if let Some(explain) = values.get("explain_toggle") {
            self.explain_toggle = ExplainToggle::from_persist(explain);
        }
        self.thread_filter = values
            .get("thread_filter")
            .map(String::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned);
        self.search_dirty = true;
        self.search_debounce.clear();
        self.detail_scroll.set(0);
        self.cursor = 0;
    }

    fn apply_named_preset(&mut self, name: &str) -> bool {
        let Some(preset) = self
            .filter_presets
            .get(SEARCH_PRESET_SCREEN_ID, name)
            .cloned()
        else {
            return false;
        };
        self.apply_preset_values(&preset.values);
        true
    }

    fn remove_named_preset(&mut self, name: &str) -> bool {
        let removed = self.filter_presets.remove(SEARCH_PRESET_SCREEN_ID, name);
        if removed {
            self.persist_filter_presets();
        }
        let recipe_removed = self.remove_recipe_named(name);
        removed || recipe_removed
    }

    /// Delete the mailbox recipe of that name (the web UI's saved search).
    fn remove_recipe_named(&mut self, name: &str) -> bool {
        let Some(pos) = self.saved_recipes.iter().position(|r| r.name == name) else {
            return false;
        };
        let Some(id) = self.saved_recipes[pos].id else {
            return false;
        };
        let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
        let deleted = self
            .open_live_metadata_operation_db_connection()
            .map(|conn| mcp_agent_mail_db::guard_db_conn(conn, "search screen delete recipe"))
            .and_then(|conn| delete_recipe(&conn, id));
        match deleted {
            Ok(()) => {
                self.saved_recipes.remove(pos);
                true
            }
            Err(error) => {
                tracing::warn!(error = %error, "search screen failed deleting recipe {name:?}");
                false
            }
        }
    }

    fn open_save_preset_dialog(&mut self) {
        self.preset_dialog_mode = PresetDialogMode::Save;
        self.save_preset_field = SavePresetField::Name;
        self.save_preset_description.clear();
        if self.save_preset_name.is_empty() {
            self.save_preset_name = "search-preset".to_string();
        }
    }

    fn open_load_preset_dialog(&mut self) {
        self.preset_dialog_mode = PresetDialogMode::Load;
        // Pick up saved searches stored since the screen last read them.
        if !self.metadata_database_url.is_empty() {
            self.recipes_loaded = false;
            self.ensure_recipes_loaded();
        }
        let entries = self.load_dialog_entries();
        self.load_preset_cursor = self.load_preset_cursor.min(entries.len().saturating_sub(1));
    }

    fn handle_save_dialog_key(&mut self, key: &ftui::KeyEvent) {
        match key.code {
            KeyCode::Escape => self.preset_dialog_mode = PresetDialogMode::None,
            KeyCode::Tab => self.save_preset_field = self.save_preset_field.next(),
            KeyCode::Backspace => match self.save_preset_field {
                SavePresetField::Name => {
                    self.save_preset_name.pop();
                }
                SavePresetField::Description => {
                    self.save_preset_description.pop();
                }
            },
            KeyCode::Enter => {
                let preset_name = self.save_preset_name.clone();
                if self.save_named_preset(&preset_name, Some(self.save_preset_description.clone()))
                {
                    self.preset_dialog_mode = PresetDialogMode::None;
                }
            }
            KeyCode::Char(ch) => match self.save_preset_field {
                SavePresetField::Name => self.save_preset_name.push(ch),
                SavePresetField::Description => self.save_preset_description.push(ch),
            },
            _ => {}
        }
    }

    fn handle_load_dialog_key(&mut self, key: &ftui::KeyEvent) {
        let entries = self.load_dialog_entries();
        match key.code {
            KeyCode::Escape => self.preset_dialog_mode = PresetDialogMode::None,
            KeyCode::Char('j') | KeyCode::Down if !entries.is_empty() => {
                self.load_preset_cursor = (self.load_preset_cursor + 1).min(entries.len() - 1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.load_preset_cursor = self.load_preset_cursor.saturating_sub(1);
            }
            KeyCode::Delete => {
                match entries.get(self.load_preset_cursor) {
                    Some(LoadDialogEntry::Preset(name)) => {
                        let _ = self.remove_named_preset(name);
                    }
                    Some(LoadDialogEntry::Recipe(recipe)) => {
                        let _ = self.remove_recipe_named(&recipe.name);
                    }
                    None => {}
                }
                let remaining = self.load_dialog_entries().len();
                if remaining == 0 {
                    self.load_preset_cursor = 0;
                    self.preset_dialog_mode = PresetDialogMode::None;
                } else {
                    self.load_preset_cursor = self.load_preset_cursor.min(remaining - 1);
                }
            }
            KeyCode::Enter => match entries.get(self.load_preset_cursor) {
                Some(LoadDialogEntry::Preset(name)) => {
                    let _ = self.apply_named_preset(name);
                    self.preset_dialog_mode = PresetDialogMode::None;
                }
                Some(LoadDialogEntry::Recipe(recipe)) => {
                    self.load_recipe(recipe);
                    self.preset_dialog_mode = PresetDialogMode::None;
                }
                None => {}
            },
            _ => {}
        }
    }

    fn rebuild_result_rows(&mut self) {
        let shared_needles = Arc::new(build_highlight_needles(&self.highlight_terms));
        self.result_rows = self
            .results
            .iter()
            .cloned()
            .map(|entry| SearchResultRow {
                entry,
                highlight_needles: Arc::clone(&shared_needles),
                sort_direction: self.sort_direction,
            })
            .collect();
    }

    /// Return cached markdown render for a message entry, generating lazily.
    fn cached_rendered_markdown(&self, entry: &ResultEntry) -> Option<Arc<Text<'static>>> {
        if entry.doc_kind != DocKind::Message {
            return None;
        }
        let body = entry
            .full_body
            .as_deref()
            .filter(|raw| !raw.trim().is_empty())?;
        let theme_key = crate::tui_theme::current_theme_env_value();
        let cache_key = RenderedTextCacheKey::Markdown(entry.id, theme_key);
        if let Some(existing) = self.rendered_cache.borrow_mut().get(cache_key) {
            return Some(existing);
        }
        let theme = crate::tui_theme::markdown_theme();
        let rendered = tui_markdown::render_body(body, &theme);
        self.bump_preview_markdown_render_count();
        Some(self.rendered_cache.borrow_mut().insert(cache_key, rendered))
    }

    /// Return cached detail text for an entry, generating lazily.
    fn cached_rendered_detail(&self, entry: &ResultEntry) -> Arc<Text<'static>> {
        let theme_key = crate::tui_theme::current_theme_env_value();
        let cache_key = RenderedTextCacheKey::Detail((
            entry.id,
            entry.doc_kind.as_str(),
            theme_key,
            self.detail_cache_generation,
        ));
        if let Some(existing) = self.rendered_cache.borrow_mut().get(cache_key) {
            return existing;
        }

        let rendered_body = self.cached_rendered_markdown(entry);
        if rendered_body.is_none() && entry.rendered_body.is_none() {
            self.bump_preview_markdown_render_count();
        }
        let tp = crate::tui_theme::TuiThemePalette::current();
        let rendered = compose_detail_text(
            entry,
            &self.highlight_terms,
            self.last_diagnostics.as_ref(),
            rendered_body.as_deref(),
            &tp,
            DetailViewMode::Markdown,
            None,
            0,
        );

        self.rendered_cache.borrow_mut().insert(cache_key, rendered)
    }

    /// Rebuild the synthetic `MailEvent` for the currently selected search result.
    fn sync_focused_event(&mut self) {
        self.focused_synthetic = self.results.get(self.cursor).and_then(|entry| {
            match entry.doc_kind {
                DocKind::Message | DocKind::Thread => {
                    Some(crate::tui_events::MailEvent::message_sent(
                        entry.id,
                        entry.from_agent.as_deref().unwrap_or(""),
                        vec![], // to-agents not stored in search results
                        &entry.title,
                        entry.thread_id.as_deref().unwrap_or(""),
                        "", // project slug not directly available
                        entry.full_body.as_deref().unwrap_or(&entry.body_preview),
                    ))
                }
                DocKind::Agent => Some(crate::tui_events::MailEvent::agent_registered(
                    &entry.title,
                    "",
                    "",
                    "",
                )),
                DocKind::Project => None, // no good synthetic event for projects
            }
        });
    }

    fn bind_search_context(
        &mut self,
        cfg: &crate::tui_bridge::ConfigSnapshot,
        source: &crate::TerminalMailbox,
    ) {
        if let Some(earlier) = &self.mailbox
            && source.supersedes(&earlier.source)
            && source.is_same_mailbox(&earlier.source)
        {
            self.reopen_mailbox(source);
        } else if self
            .mailbox
            .as_ref()
            .is_some_and(|db| source.supersedes(&db.source))
            || (!self.metadata_database_url.is_empty()
                && self.metadata_database_url != cfg.raw_database_url)
        {
            // IDs (including pinned project IDs and preview cache keys)
            // are local to one mailbox. Keep a scoped search constrained
            // until the operator chooses a project in the new mailbox.
            self.mailbox = None;
            self.db_conn_attempted = false;
            self.scope_project = None;
            self.scope_label = None;
            self.last_loaded_search_signature = None;
            self.last_diagnostics = None;
            self.focused_synthetic = None;
            self.clear_search_results_state();
            *self.rendered_cache.get_mut() = RenderedTextCache::default();
            self.saved_recipes.clear();
            self.query_history.clear();
            self.history_cursor = None;
            self.recipes_loaded = false;
        }
        if self.metadata_database_url != cfg.raw_database_url {
            self.metadata_database_url.clone_from(&cfg.raw_database_url);
            self.recipes_loaded = false;
        }
    }

    /// The poller opened this mailbox anew. Carry the chosen project over and
    /// let go of everything that is known by an id of the earlier database.
    fn reopen_mailbox(&mut self, source: &crate::TerminalMailbox) {
        self.tried_source = source.clone();
        let reopened = match SearchMailbox::open(source.clone(), "search screen") {
            Ok(Some(mailbox)) => mailbox,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "search screen could not reopen the mailbox");
                return;
            }
        };
        if let Some(earlier) = self.mailbox.replace(reopened)
            && let (Some(id), Some(mailbox)) = (self.scope_project, &self.mailbox)
        {
            self.scope_project = mailbox.project_id_from(&earlier, id);
        }
        self.scope_label = None;
        self.last_loaded_search_signature = None;
        self.last_diagnostics = None;
        self.focused_synthetic = None;
        self.clear_search_results_state();
        *self.rendered_cache.get_mut() = RenderedTextCache::default();
    }

    fn open_live_metadata_operation_db_connection(&self) -> Result<DbConn, String> {
        let sqlite_path =
            crate::resolve_server_database_url_sqlite_path(&self.metadata_database_url)
                .ok_or_else(|| "Search metadata database unavailable".to_string())?;
        if !sqlite_path.exists() {
            return Err("Search metadata database unavailable".to_string());
        }
        crate::open_interactive_sync_db_connection(sqlite_path.to_string_lossy().as_ref())
            .map_err(|e| format!("Search metadata database unavailable: {e}"))
    }

    /// Ensure we have DB connections.
    fn ensure_db_conn(&mut self, source: crate::TerminalMailbox) {
        if !self.db_conn_attempted {
            self.db_conn_attempted = true;
            self.tried_source = source.clone();
            match SearchMailbox::open(source, "search screen") {
                Ok(mailbox) => self.mailbox = mailbox,
                Err(error) => {
                    self.mailbox = None;
                    tracing::warn!(error = %error, "search screen db bind failed");
                }
            }
        }
        self.ensure_recipes_loaded();
        self.db_context_unavailable = self.mailbox.is_none();
    }

    /// Build a `SearchQuery` from the current facet state.
    #[cfg(test)]
    fn build_query(&self) -> SearchQuery {
        let raw = self.query_input.value().trim().to_string();
        let doc_kind = self.doc_kind_filter.doc_kind().unwrap_or(DocKind::Message);

        let mut query = SearchQuery {
            text: raw,
            doc_kind,
            limit: Some(MAX_RESULTS),
            ..Default::default()
        };

        // Apply ranking mode
        query.ranking = self.sort_direction.ranking();

        // Apply importance facet
        if let Some(imp) = self.importance_filter.importance() {
            query.importance = vec![imp];
        }

        // Apply ack filter
        if let Some(ack) = self.ack_filter.filter_value() {
            query.ack_required = Some(ack);
        }

        // Apply thread filter
        if let Some(ref tid) = self.thread_filter {
            query.thread_id = Some(tid.clone());
        }

        query
    }

    /// Execute the search using sync DB connection.
    #[allow(clippy::too_many_lines)]
    fn execute_search(&mut self, state: &TuiSharedState) {
        let started = Instant::now();
        let cfg = state.config_snapshot();
        let source = state.terminal_mailbox();
        // The same mailbox opened anew must not take the reader's place away.
        let place = (source.is_same_mailbox(&self.tried_source)
            && source.supersedes(&self.tried_source))
        .then(|| self.results.get(self.cursor))
        .flatten()
        .map(|entry| {
            let known = (entry.doc_kind, entry.id, entry.title.clone());
            (known, self.detail_scroll.get())
        });
        self.bind_search_context(&cfg, &source);
        let raw = self.query_input.value().trim().to_string();
        let previous_diagnostics = self.last_diagnostics.clone();
        self.search_exec_count = self.search_exec_count.saturating_add(1);
        let facet_signature = self.facet_signature();
        let search_signature = self.current_search_signature();
        if !self.last_facet_signature.is_empty() && facet_signature != self.last_facet_signature {
            // ubs:ignore — compares public search-filter cache keys, not cryptographic signatures or secrets
            self.facet_rebuild_count = self.facet_rebuild_count.saturating_add(1);
        }
        self.last_facet_signature = facet_signature;
        self.last_query.clone_from(&raw);
        self.last_diagnostics = None;
        self.last_error = validate_query_syntax(&raw);
        if self.last_error.is_some() {
            self.query_assistance = None;
            self.highlight_terms.clear();
            self.clear_search_results_state();
            self.search_dirty = false;
            self.last_search_ms = None;
            return;
        }

        self.query_assistance = if raw.is_empty() {
            None
        } else {
            let assistance = parse_query_assistance(&raw);
            if assistance.applied_filter_hints.is_empty() && assistance.did_you_mean.is_empty() {
                None
            } else {
                Some(assistance)
            }
        };

        self.highlight_terms = extract_query_terms(&raw);

        self.ensure_db_conn(source);
        let Some(mailbox) = self.mailbox.take() else {
            let preserved_stale = self.can_preserve_previous_results_on_failure(&search_signature);
            if preserved_stale {
                self.last_diagnostics = previous_diagnostics;
            } else {
                self.last_diagnostics = None;
                self.clear_search_results_state();
                self.last_search_ms = None;
            }
            self.search_dirty = false;
            self.db_context_unavailable = true;
            self.db_conn_attempted = false; // allow retry on next tick
            if SearchMailbox::is_behind(None, &self.tried_source) {
                self.search_dirty = true;
                self.search_debounce.defer_for(super::FAILED_READ_PAUSE);
            }
            self.emit_db_unavailable_diagnostic(
                state,
                "database connection unavailable",
                preserved_stale,
            );
            return;
        };
        self.db_context_unavailable = false;

        let search_result = self.search_current_view(&mailbox, &raw);
        self.mailbox = Some(mailbox);

        let results = match search_result {
            Ok(results) => results,
            Err(error) => {
                let is_structural =
                    error.contains("table not found") || error.contains("no such table");
                let is_busy = mcp_agent_mail_db::is_lock_error(&error);
                self.last_error = Some(error);
                let preserved_stale =
                    self.can_preserve_previous_results_on_failure(&search_signature);
                if preserved_stale {
                    self.last_diagnostics = previous_diagnostics;
                } else {
                    self.last_diagnostics = None;
                    self.clear_search_results_state();
                    self.last_search_ms = None;
                }
                self.search_dirty = false;
                // Self-heal: drop the connection on structural errors so a
                // fresh one is opened (with schema guarantee).  Schedule a
                // delayed retry (~5 s) to avoid hot-looping on persistent
                // failures while still recovering automatically.  This must
                // run AFTER search_dirty=false so the retry flag sticks.
                if is_structural {
                    self.mailbox = None;
                    self.db_conn_attempted = false;
                }
                // A busy database passes with nothing else to say so.
                if is_structural || is_busy {
                    self.search_dirty = true;
                    self.search_debounce.defer_for(super::FAILED_READ_PAUSE);
                }
                return;
            }
        };

        self.total_sql_rows = results.len();
        self.results = results;
        // Taken anew: the search may have pinned the project of a link.
        self.last_loaded_search_signature = Some(self.current_search_signature());
        self.refresh_detail_cache_generation();

        // Generate zero-result guidance from TUI facet state
        self.guidance = if self.results.is_empty() && !raw.is_empty() {
            Some(self.build_guidance())
        } else {
            None
        };

        // Clamp cursor
        if self.results.is_empty() {
            self.cursor = 0;
        } else {
            self.cursor = self.cursor.min(self.results.len() - 1);
        }
        self.detail_scroll.set(0);
        if let Some(((kind, id, title), scroll)) = place
            && let Some(row) = self
                .results
                .iter()
                .position(|entry| (entry.doc_kind, entry.id) == (kind, id) && entry.title == title)
        {
            self.cursor = row;
            self.detail_scroll.set(scroll);
        }
        self.rebuild_result_rows();
        self.search_dirty = false;
        let elapsed_ms = started.elapsed().as_millis();
        self.last_search_ms = Some(u32::try_from(elapsed_ms).unwrap_or(u32::MAX));

        let raw_count = u64::try_from(self.total_sql_rows).unwrap_or(u64::MAX);
        let rendered_count = u64::try_from(self.results.len()).unwrap_or(u64::MAX);
        let dropped_count = raw_count.saturating_sub(rendered_count);
        let transport_mode = cfg.transport_mode().to_string();
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "search".to_string(),
            scope: "search_cockpit.results".to_string(),
            query_params: format!(
                "doc_kind={};importance={};ack={};sort={};field_scope={};search_mode={};elapsed_ms={elapsed_ms}",
                self.doc_kind_filter.label(),
                self.importance_filter.label(),
                self.ack_filter.label(),
                self.sort_direction.label(),
                self.field_scope.label(),
                self.search_mode.label(),
            ),
            raw_count,
            rendered_count,
            dropped_count,
            timestamp_micros: chrono::Utc::now().timestamp_micros(),
            db_url: cfg.database_url,
            storage_root: cfg.storage_root,
            transport_mode,
            auth_enabled: cfg.auth_enabled,
        });

        self.record_history();
    }

    #[allow(clippy::unused_self)] // consistent signature across screens
    fn emit_db_unavailable_diagnostic(
        &self,
        state: &TuiSharedState,
        reason: &str,
        preserved_stale: bool,
    ) {
        let reason = sanitize_diagnostic_value(reason);
        let cfg = state.config_snapshot();
        let transport_mode = cfg.transport_mode().to_string();
        let raw_count = if preserved_stale {
            u64::try_from(self.total_sql_rows).unwrap_or(u64::MAX)
        } else {
            0
        };
        let rendered_count = if preserved_stale {
            u64::try_from(self.results.len()).unwrap_or(u64::MAX)
        } else {
            0
        };
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "search".to_string(),
            scope: "search_cockpit.db_unavailable".to_string(),
            query_params: format!(
                "filter=db_context_unavailable;reason={reason};preserved_stale={preserved_stale}"
            ),
            raw_count,
            rendered_count,
            dropped_count: raw_count.saturating_sub(rendered_count),
            timestamp_micros: chrono::Utc::now().timestamp_micros(),
            db_url: cfg.database_url,
            storage_root: cfg.storage_root,
            transport_mode,
            auth_enabled: cfg.auth_enabled,
        });
    }

    /// Build zero-result recovery guidance from current TUI facet state.
    fn build_guidance(&self) -> ZeroResultGuidance {
        let mut suggestions = Vec::new();

        if self.importance_filter != ImportanceFilter::Any {
            suggestions.push(RecoverySuggestion {
                kind: "drop_importance_filter".to_string(),
                label: "Remove importance filter".to_string(),
                detail: Some(format!(
                    "Currently filtering to \"{}\". Try removing the importance constraint.",
                    self.importance_filter.label()
                )),
            });
        }
        if self.ack_filter != AckFilter::Any {
            suggestions.push(RecoverySuggestion {
                kind: "drop_ack_filter".to_string(),
                label: "Remove ack-required filter".to_string(),
                detail: None,
            });
        }
        if self.thread_filter.is_some() {
            suggestions.push(RecoverySuggestion {
                kind: "drop_thread_filter".to_string(),
                label: "Remove thread filter".to_string(),
                detail: Some("Search across all threads instead of a single thread.".to_string()),
            });
        }
        if let Some(ref assist) = self.query_assistance {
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
        if suggestions.is_empty() {
            suggestions.push(RecoverySuggestion {
                kind: "simplify_query".to_string(),
                label: "Simplify search terms".to_string(),
                detail: Some("Try fewer or broader keywords.".to_string()),
            });
        }

        let count = suggestions.len();
        ZeroResultGuidance {
            summary: format!(
                "No results found. {count} suggestion{s} available to broaden your search.",
                count = count,
                s = if count == 1 { "" } else { "s" }
            ),
            suggestions,
        }
    }

    /// Resolve the scope and all selected document kinds from one source.
    fn search_current_view(
        &mut self,
        mailbox: &SearchMailbox,
        raw: &str,
    ) -> Result<Vec<ResultEntry>, String> {
        let conn = mailbox.db.conn();
        let (project_id, product_id) = self.resolve_scope(conn)?;
        let search = (!raw.is_empty())
            .then(|| UnifiedSearch::new(mailbox, raw))
            .transpose()
            .map_err(|error| format!("Search failed: {error}"))?;
        let selected_kind = self.doc_kind_filter.doc_kind();
        let mut results = Vec::new();
        for kind in [DocKind::Message, DocKind::Agent, DocKind::Project] {
            if selected_kind.is_some_and(|selected| selected != kind) {
                continue;
            }
            results.extend(match kind {
                DocKind::Message | DocKind::Thread => {
                    self.search_messages(conn, search.as_ref(), project_id, product_id)?
                }
                DocKind::Agent | DocKind::Project => {
                    Self::search_metadata(conn, search.as_ref(), kind, project_id, product_id)?
                }
            });
        }
        sort_results(&mut results, self.sort_direction);
        results.truncate(MAX_RESULTS);
        Ok(results)
    }

    /// Search messages via the unified search service for non-empty queries.
    fn search_messages(
        &mut self,
        conn: &DbConn,
        search: Option<&UnifiedSearch<'_>>,
        project_id: Option<i64>,
        product_id: Option<i64>,
    ) -> Result<Vec<ResultEntry>, String> {
        let Some(search) = search else {
            return self.search_messages_recent(conn, project_id, product_id);
        };

        let mut query = SearchQuery {
            text: search.text.to_owned(),
            text_fields: self.field_scope.text_fields(),
            doc_kind: DocKind::Message,
            project_id,
            product_id,
            limit: Some(MAX_RESULTS),
            explain: self.explain_toggle.is_on(),
            ranking: self.sort_direction.ranking(),
            ..Default::default()
        };

        if let Some(imp) = self.importance_filter.importance() {
            query.importance = vec![imp];
        }
        if let Some(ack) = self.ack_filter.filter_value() {
            query.ack_required = Some(ack);
        }
        if let Some(ref tid) = self.thread_filter {
            query.thread_id = Some(tid.clone());
        }

        match run_unified_search(&query, self.search_mode, search) {
            Ok(resp) => {
                self.last_diagnostics =
                    derive_tui_degraded_diagnostics(resp.explain.as_ref(), self.search_mode);
                Ok(map_unified_results(resp.results, &self.highlight_terms))
            }
            Err(e) => Err(format!("Search failed: {e}")),
        }
    }

    /// Recent messages view (empty query).
    fn search_messages_recent(
        &mut self,
        conn: &DbConn,
        project_id: Option<i64>,
        product_id: Option<i64>,
    ) -> Result<Vec<ResultEntry>, String> {
        self.last_diagnostics = derive_tui_degraded_diagnostics(None, self.search_mode);
        let mut where_clauses: Vec<&str> = Vec::new();
        let mut params: Vec<Value> = Vec::new();

        if let Some(project) = project_id {
            where_clauses.push("m.project_id = ?");
            params.push(Value::BigInt(project));
        }
        if let Some(product) = product_id {
            where_clauses.push(
                "m.project_id IN (SELECT project_id FROM product_project_links WHERE product_id = ?)",
            );
            params.push(Value::BigInt(product));
        }

        if let Some(ref imp) = self.importance_filter.filter_string() {
            where_clauses.push("m.importance = ?");
            params.push(Value::Text(imp.clone()));
        }
        if let Some(ack) = self.ack_filter.filter_value() {
            where_clauses.push("m.ack_required = ?");
            params.push(Value::BigInt(i64::from(ack)));
        }
        if let Some(ref tid) = self.thread_filter {
            where_clauses.push("m.thread_id = ?");
            params.push(Value::Text(tid.clone()));
        }

        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", where_clauses.join(" AND "))
        };

        // The engine takes the newest mail off its index only without a tie
        // break and without a join, or it sorts all mail first. So keys come
        // first, ties are settled here, then rows and names are read by key.
        let newest_first = self.sort_direction != SortDirection::OldestFirst;
        let read_keys = |sql: &str, params: &[Value]| -> Result<Vec<(i64, i64, i64)>, String> {
            let rows = conn
                .query_sync(sql, params)
                .map_err(|e| format!("Search failed: {e}"))?;
            Ok(rows
                .iter()
                .filter_map(|row| {
                    Some((
                        row.get_named("created_ts").unwrap_or(0),
                        row.get_named("id").ok()?,
                        row.get_named("sender_id").unwrap_or(0),
                    ))
                })
                .collect())
        };
        let select = format!("SELECT m.id, m.created_ts, m.sender_id FROM messages m{where_sql}");
        let direction = if newest_first { "DESC" } else { "ASC" };
        let mut keys = read_keys(
            &format!("{select} ORDER BY m.created_ts {direction} LIMIT {MAX_RESULTS}"),
            &params,
        )?;
        if keys.len() == MAX_RESULTS
            && let Some(&(moment, ..)) = keys.last()
        {
            // Of several messages of one moment the lowest IDs belong in the list.
            let also = if where_clauses.is_empty() {
                "WHERE"
            } else {
                "AND"
            };
            params.push(Value::BigInt(moment));
            keys.extend(read_keys(
                &format!("{select} {also} m.created_ts = ?"),
                &params,
            )?);
        }
        keys.sort_unstable_by(|(a_time, a_id, _), (b_time, b_id, _)| {
            let by_time = if newest_first {
                b_time.cmp(a_time)
            } else {
                a_time.cmp(b_time)
            };
            by_time.then(a_id.cmp(b_id))
        });
        keys.dedup();
        keys.truncate(MAX_RESULTS);
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        let sql = format!(
            "SELECT m.id, m.subject, m.importance, m.ack_required, m.created_ts, \
             m.thread_id, m.body_md, m.project_id, 0.0 AS score \
             FROM messages m WHERE m.id IN ({})",
            vec!["?"; keys.len()].join(", ")
        );
        let ids: Vec<Value> = keys.iter().map(|(_, id, _)| Value::BigInt(*id)).collect();
        let mut found: HashMap<i64, ResultEntry> =
            query_message_rows(conn, &sql, &ids, &self.highlight_terms)
                .map_err(|e| format!("Search failed: {e}"))?
                .into_iter()
                .map(|entry| (entry.id, entry))
                .collect();
        let names = super::names_by_key(
            conn,
            "agents",
            "name",
            keys.iter().map(|(_, _, sender)| *sender),
        )
        .map_err(|e| format!("Search failed: {e}"))?;
        Ok(keys
            .iter()
            .filter_map(|(_, id, sender)| {
                let mut entry = found.remove(id)?;
                if let Some(name) = names.get(sender) {
                    entry.from_agent = Some(name.clone());
                }
                Some(entry)
            })
            .collect())
    }

    /// Search agent or project metadata inside the same facet as the messages.
    fn search_metadata(
        conn: &DbConn,
        search: Option<&UnifiedSearch<'_>>,
        kind: DocKind,
        project_id: Option<i64>,
        product_id: Option<i64>,
    ) -> Result<Vec<ResultEntry>, String> {
        let Some(search) = search else {
            let (select, column, order) = match kind {
                DocKind::Agent => (
                    "SELECT id, name, task_description, project_id, 0.0 AS score FROM agents",
                    "project_id",
                    "name, id",
                ),
                DocKind::Project => (
                    "SELECT id, slug, human_key, 0.0 AS score FROM projects",
                    "id",
                    "slug",
                ),
                _ => unreachable!("expected metadata kind"),
            };
            let mut predicates = Vec::new();
            let mut params = Vec::new();
            if let Some(id) = project_id {
                predicates.push(format!("{column} = ?"));
                params.push(Value::BigInt(id));
            }
            if let Some(id) = product_id {
                predicates.push(format!("{column} IN (SELECT project_id FROM product_project_links WHERE product_id = ?)"));
                params.push(Value::BigInt(id));
            }
            let filter = if predicates.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", predicates.join(" AND "))
            };
            let sql = format!("{select}{filter} ORDER BY {order} LIMIT 100");
            return if kind == DocKind::Agent {
                query_agent_rows(conn, &sql, &params)
            } else {
                query_project_rows(conn, &sql, &params)
            };
        };
        let query = SearchQuery {
            text: search.text.to_owned(),
            doc_kind: kind,
            project_id,
            product_id,
            limit: Some(MAX_RESULTS),
            ..Default::default()
        };
        match run_unified_search(&query, SearchModeFilter::Auto, search) {
            Ok(resp) => Ok(map_unified_results(resp.results, &[])),
            Err(e) => Err(format!("Search failed: {e}")),
        }
    }

    /// Toggle the active facet's value.
    #[allow(clippy::missing_const_for_fn)] // mutates self through .next() chains
    fn toggle_active_facet(&mut self) {
        match self.active_facet {
            FacetSlot::Scope => self.cycle_scope(),
            FacetSlot::DocKind => self.doc_kind_filter = self.doc_kind_filter.next(),
            FacetSlot::Importance => self.importance_filter = self.importance_filter.next(),
            FacetSlot::AckStatus => self.ack_filter = self.ack_filter.next(),
            FacetSlot::SortOrder => self.sort_direction = self.sort_direction.next(),
            FacetSlot::FieldScope => self.field_scope = self.field_scope.next(),
            FacetSlot::SearchMode => self.search_mode = self.search_mode.next(),
            FacetSlot::Explain => self.explain_toggle = self.explain_toggle.next(),
        }
        self.search_dirty = true;
        self.search_debounce.clear();
    }

    /// Global → Project → Product → Global. The scope pins to the selected
    /// result's project, and keeps its pin when nothing is selected.
    fn cycle_scope(&mut self) {
        if let Some(project) = self.results.get(self.cursor).and_then(|r| r.project_id) {
            self.scope_project = Some(project);
            self.linked_scope = None;
        }
        self.scope_mode = self.scope_mode.next();
        self.scope_label = None;
    }

    /// Project/Product scope as `(project_id, product_id)` for a cockpit
    /// search, resolved from the pinned project; refreshes the facet label.
    fn resolve_scope(&mut self, conn: &DbConn) -> Result<(Option<i64>, Option<i64>), String> {
        self.scope_label = None;
        if self.scope_mode == ScopeMode::Global {
            self.linked_scope = None;
            return Ok((None, None));
        }
        if let Some(slug) = &self.linked_scope {
            let id = conn
                .query_sync(
                    "SELECT id FROM projects WHERE slug = ?",
                    &[Value::Text(slug.clone())],
                )
                .map_err(|e| format!("Scope lookup failed: {e}"))?
                .first()
                .and_then(|row| row.get_named::<i64>("id").ok())
                .ok_or_else(|| format!("Project {slug} is not in this mailbox"))?;
            self.scope_project = Some(id);
            self.linked_scope = None;
        }
        let project = self.scope_project.ok_or_else(|| {
            format!(
                "{} scope needs a project: select a result, then set Scope again",
                self.scope_mode.label()
            )
        })?;
        let slug = conn
            .query_sync(
                "SELECT slug FROM projects WHERE id = ?",
                &[Value::BigInt(project)],
            )
            .map_err(|e| format!("Scope lookup failed: {e}"))?
            .first()
            .and_then(|row| row.get_named::<String>("slug").ok())
            .ok_or_else(|| format!("Scope project #{project} no longer exists"))?;
        if self.scope_mode == ScopeMode::Project {
            self.scope_label = Some(slug);
            return Ok((Some(project), None));
        }
        let rows = conn
            .query_sync(
                "SELECT p.id AS id, p.name AS name FROM product_project_links l \
                 JOIN products p ON p.id = l.product_id \
                 WHERE l.project_id = ? ORDER BY p.id LIMIT 1",
                &[Value::BigInt(project)],
            )
            .map_err(|e| format!("Scope lookup failed: {e}"))?;
        let product = rows
            .first()
            .and_then(|row| {
                Some((
                    row.get_named::<i64>("id").ok()?,
                    row.get_named::<String>("name").ok()?,
                ))
            })
            .ok_or_else(|| format!("Project {slug} belongs to no product"))?;
        self.scope_label = Some(product.1);
        Ok((None, Some(product.0)))
    }

    /// The pinned project while a Project or Product scope is on.
    fn pinned_scope_project(&self) -> Option<i64> {
        self.scope_project
            .filter(|_| self.scope_mode != ScopeMode::Global)
    }

    /// The Scope facet's value, naming what it narrows to once resolved.
    fn scope_value_label(&self) -> String {
        match &self.scope_label {
            Some(target) if self.scope_mode != ScopeMode::Global => {
                format!("{}: {target}", self.scope_mode.label())
            }
            _ => self.scope_mode.label().to_string(),
        }
    }

    /// Clear all facets to defaults.
    fn reset_facets(&mut self) {
        self.scope_mode = ScopeMode::Global;
        self.scope_label = None;
        self.doc_kind_filter = DocKindFilter::Messages;
        self.importance_filter = ImportanceFilter::Any;
        self.ack_filter = AckFilter::Any;
        self.sort_direction = SortDirection::NewestFirst;
        self.field_scope = FieldScope::default();
        self.search_mode = SearchModeFilter::default();
        self.explain_toggle = ExplainToggle::default();
        self.thread_filter = None;
        self.search_dirty = true;
        self.search_debounce.clear();
    }

    fn set_cursor_from_results_click(&mut self, y: u16) {
        let list = self.last_list_area.get();
        if y < list.y || y >= list.bottom() {
            return;
        }
        let clicked = self.list_state.borrow().scroll_offset() + usize::from(y - list.y);
        if clicked < self.results.len() {
            self.cursor = clicked;
            self.detail_scroll.set(0);
        }
    }

    fn facet_slot_from_click(&self, y: u16) -> Option<FacetSlot> {
        let area = self.last_facet_area.get();
        let inner = pane_block(area).inner(area);
        if y < inner.y || y >= inner.bottom() {
            return None;
        }
        let row = usize::from(y - inner.y);
        FacetSlot::RAIL.get(row / 2).copied()
    }

    fn set_active_facet_from_click(&mut self, y: u16) -> bool {
        if let Some(slot) = self.facet_slot_from_click(y) {
            self.active_facet = slot;
            true
        } else {
            false
        }
    }

    const fn detail_visible(&self) -> bool {
        let area = self.last_detail_area.get();
        area.width > 0 && area.height > 0
    }

    fn scroll_detail_by(&self, delta: isize) {
        let max = self.last_detail_max_scroll.get();
        if delta.is_negative() {
            self.detail_scroll.set(
                self.detail_scroll
                    .get()
                    .saturating_sub(delta.unsigned_abs())
                    .min(max),
            );
        } else {
            #[allow(clippy::cast_sign_loss)]
            let add = delta as usize;
            self.detail_scroll
                .set(self.detail_scroll.get().saturating_add(add).min(max));
        }
    }

    /// Load saved recipes and recent history from the DB (once).
    fn ensure_recipes_loaded(&mut self) {
        if self.recipes_loaded {
            return;
        }
        // The nominal list helpers self-heal their tables with DDL. Treat the
        // entire open + schema/list sequence as a write so a recovery
        // promotion cannot swap the live generation underneath the raw fd.
        let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
        let Ok(conn) = self.open_live_metadata_operation_db_connection() else {
            return;
        };
        let conn =
            mcp_agent_mail_db::guard_db_conn(conn, "search screen recipe/history schema and list");
        let recipes = list_recipes(&conn);
        let history = list_recent_history(&conn, 50);
        if let Ok(saved_recipes) = recipes.as_ref() {
            self.saved_recipes = saved_recipes.clone();
        }
        if let Ok(query_history) = history.as_ref() {
            self.query_history = query_history.clone();
        }
        match (recipes, history) {
            (Ok(_), Ok(_)) => {
                self.recipes_loaded = true;
            }
            (recipes_result, history_result) => {
                if let Err(error) = recipes_result {
                    tracing::warn!(error = %error, "search screen failed loading saved recipes");
                }
                if let Err(error) = history_result {
                    tracing::warn!(error = %error, "search screen failed loading query history");
                }
            }
        }
    }

    /// Record the current query to history.
    fn record_history(&mut self) {
        let text = self.query_input.value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let entry = QueryHistoryEntry {
            query_text: text,
            doc_kind: self.doc_kind_filter.route_value().to_string(),
            scope_mode: self.scope_mode,
            scope_id: self.pinned_scope_project(),
            result_count: i64::try_from(self.results.len()).unwrap_or(0),
            executed_ts: now_micros(),
            ..Default::default()
        };
        let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
        if let Ok(conn) = self.open_live_metadata_operation_db_connection() {
            let conn = mcp_agent_mail_db::guard_db_conn(conn, "search screen insert history");
            // History is a convenience list in the live mailbox: keep it
            // bounded instead of growing a row per search forever.
            if insert_history(&conn, &entry).is_ok() {
                let _ = prune_history(&conn, QUERY_HISTORY_KEEP);
            }
        }
        // Prepend to in-memory history
        self.query_history.insert(0, entry);
        self.query_history.truncate(50);
        self.history_cursor = None;
    }

    /// Save the current search state as the mailbox recipe of that name,
    /// replacing an existing one (keeping its pin and use count).
    fn save_current_as_recipe(&mut self, name: &str, description: &str) {
        let mut recipe = SearchRecipe {
            name: name.to_string(),
            description: description.to_string(),
            query_text: self.query_input.value().trim().to_string(),
            doc_kind: self.doc_kind_filter.route_value().to_string(),
            scope_mode: self.scope_mode,
            scope_id: self.pinned_scope_project(),
            importance_filter: self.importance_filter.filter_string().unwrap_or_default(),
            ack_filter: match self.ack_filter {
                AckFilter::Any => "any".to_string(),
                AckFilter::Required => "required".to_string(),
                AckFilter::NotRequired => "not_required".to_string(),
            },
            sort_mode: self.sort_direction.route_value().to_string(),
            thread_filter: self.thread_filter.clone(),
            ..Default::default()
        };
        // Decide update-or-insert against the mailbox, not a stale list (the
        // web UI or another TUI may have changed it since it was read).
        if !self.metadata_database_url.is_empty() {
            self.recipes_loaded = false;
            self.ensure_recipes_loaded();
        }
        let existing = self
            .saved_recipes
            .iter()
            .position(|r| r.name == name)
            .and_then(|pos| self.saved_recipes[pos].id.map(|id| (pos, id)));
        let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
        let Ok(conn) = self
            .open_live_metadata_operation_db_connection()
            .map(|conn| mcp_agent_mail_db::guard_db_conn(conn, "search screen save recipe"))
        else {
            return;
        };
        if let Some((pos, id)) = existing {
            let current = &self.saved_recipes[pos];
            recipe.id = Some(id);
            recipe.pinned = current.pinned;
            recipe.use_count = current.use_count;
            recipe.created_ts = current.created_ts;
            match update_recipe(&conn, &recipe) {
                Ok(()) => self.saved_recipes[pos] = recipe,
                Err(error) => {
                    tracing::warn!(error = %error, "search screen failed updating recipe {name:?}");
                }
            }
            return;
        }
        if let Ok(id) = insert_recipe(&conn, &recipe) {
            recipe.id = Some(id);
            self.saved_recipes.insert(0, recipe);
            // Evict oldest non-pinned recipes when over the cap.
            while self.saved_recipes.len() > MAX_RECIPES {
                if let Some(pos) = self.saved_recipes.iter().rposition(|r| !r.pinned) {
                    self.saved_recipes.remove(pos);
                } else {
                    break; // all remaining are pinned
                }
            }
        }
    }

    /// Put a text into the query box as if typed, so that the next words follow
    /// it: `set_value` leaves the cursor where it was.
    fn set_query_text(&mut self, text: &str) {
        self.query_input.clear();
        self.query_input.insert_text(text);
    }

    /// Load a recipe into the current search state.
    fn load_recipe(&mut self, recipe: &SearchRecipe) {
        self.set_query_text(&recipe.query_text);
        self.scope_mode = recipe.scope_mode;
        if recipe.scope_id.is_some() {
            self.scope_project = recipe.scope_id;
            self.linked_scope = None;
        }
        self.scope_label = None;
        self.importance_filter = ImportanceFilter::from_persist(&recipe.importance_filter);
        self.doc_kind_filter = match recipe.doc_kind.as_str() {
            "agents" => DocKindFilter::Agents,
            "projects" => DocKindFilter::Projects,
            "all" => DocKindFilter::All,
            _ => DocKindFilter::Messages,
        };
        self.sort_direction = match recipe.sort_mode.as_str() {
            "oldest" => SortDirection::OldestFirst,
            "relevance" => SortDirection::Relevance,
            _ => SortDirection::NewestFirst,
        };
        self.ack_filter = match recipe.ack_filter.as_str() {
            "required" => AckFilter::Required,
            "not_required" => AckFilter::NotRequired,
            _ => AckFilter::Any,
        };
        self.thread_filter.clone_from(&recipe.thread_filter);
        self.search_dirty = true;
        self.search_debounce.clear();

        // Touch the recipe's use count
        if let Some(id) = recipe.id {
            let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
            if let Ok(conn) = self.open_live_metadata_operation_db_connection() {
                let conn = mcp_agent_mail_db::guard_db_conn(conn, "search screen touch recipe");
                let _ = touch_recipe(&conn, id);
            }
        }
    }

    fn facet_signature(&self) -> String {
        let importance = self
            .importance_filter
            .filter_string()
            .unwrap_or_else(|| "any".to_string());
        let ack = match self.ack_filter {
            AckFilter::Any => "any",
            AckFilter::Required => "required",
            AckFilter::NotRequired => "not_required",
        };
        let field_scope = match self.field_scope {
            FieldScope::SubjectAndBody => "subject_and_body",
            FieldScope::SubjectOnly => "subject_only",
            FieldScope::BodyOnly => "body_only",
        };
        let search_mode = match self.search_mode {
            SearchModeFilter::Auto => "auto",
            SearchModeFilter::Lexical => "lexical",
            SearchModeFilter::Semantic => "semantic",
            SearchModeFilter::Hybrid => "hybrid",
        };
        let thread = self
            .thread_filter
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("-");
        let explain = if self.explain_toggle.is_on() {
            "on"
        } else {
            "off"
        };
        format!(
            "scope={}{};type={};imp={};ack={};sort={};field={};mode={};explain={};thread={thread}",
            self.scope_mode.as_str(),
            self.linked_scope
                .clone()
                .or_else(|| self.pinned_scope_project().map(|id| id.to_string()))
                .map_or_else(String::new, |project| format!("@{project}")),
            self.doc_kind_filter.route_value(),
            importance,
            ack,
            self.sort_direction.route_value(),
            field_scope,
            search_mode,
            explain,
        )
    }

    fn current_search_signature(&self) -> SearchExecutionSignature {
        SearchExecutionSignature {
            raw_query: self.query_input.value().trim().to_string(),
            facet_signature: self.facet_signature(),
        }
    }

    fn can_preserve_previous_results_on_failure(
        &self,
        signature: &SearchExecutionSignature,
    ) -> bool {
        !self.results.is_empty() && self.last_loaded_search_signature.as_ref() == Some(signature) // ubs:ignore — search execution cache key equality controls result reuse, not authentication
    }

    fn clear_search_results_state(&mut self) {
        self.results.clear();
        self.result_rows.clear();
        self.total_sql_rows = 0;
        self.guidance = None;
        self.cursor = 0;
        self.detail_scroll.set(0);
        self.refresh_detail_cache_generation();
    }

    fn detail_cache_signature(&self) -> String {
        let mut terms: Vec<String> = self
            .highlight_terms
            .iter()
            .filter(|term| !term.negated && !term.text.is_empty())
            .map(|term| format!("{:?}:{}", term.kind, term.text.to_lowercase()))
            .collect();
        terms.sort_unstable();
        let term_sig = terms.join("|");
        let diag_sig = self.last_diagnostics.as_ref().map_or_else(
            || "none".to_string(),
            |diag| {
                format!(
                    "degraded={};fallback={};timeout={};budget={};budget_exhausted={};hint={}",
                    diag.degraded,
                    diag.fallback_mode.as_deref().unwrap_or("-"),
                    diag.timeout_stage.as_deref().unwrap_or("-"),
                    diag.budget_tier.as_deref().unwrap_or("-"),
                    diag.budget_exhausted
                        .map_or_else(|| "-".to_string(), |value| value.to_string()),
                    diag.remediation_hint.as_deref().unwrap_or("-"),
                )
            },
        );
        format!("terms={term_sig};diag={diag_sig}")
    }

    fn refresh_detail_cache_generation(&mut self) {
        let signature = self.detail_cache_signature();
        if signature != self.last_detail_cache_signature {
            // ubs:ignore — invalidates rendered search details by public terms/diagnostics cache key
            // Remove the old generation instead of retaining unreachable
            // detail renders. This also invalidates correctly at u64::MAX.
            self.rendered_cache.get_mut().discard_details();
            self.detail_cache_generation = self.detail_cache_generation.saturating_add(1);
            self.last_detail_cache_signature = signature;
        }
    }

    fn bump_preview_markdown_render_count(&self) {
        self.preview_markdown_render_count
            .set(self.preview_markdown_render_count.get().saturating_add(1));
    }

    fn route_string(&self) -> String {
        let mut params: Vec<(&'static str, String)> = Vec::new();

        let q = self.query_input.value().trim();
        if !q.is_empty() {
            params.push(("q", url_encode_component(q)));
        }
        if self.scope_mode != ScopeMode::Global {
            params.push(("scope", self.scope_mode.as_str().to_string()));
            if let Some(project) = self.pinned_scope_project() {
                params.push(("scope_id", project.to_string()));
            }
        }
        if self.doc_kind_filter != DocKindFilter::Messages {
            params.push(("type", self.doc_kind_filter.route_value().to_string()));
        }
        if let Some(imp) = self.importance_filter.filter_string() {
            params.push(("imp", url_encode_component(&imp)));
        }
        if let Some(ack) = self.ack_filter.filter_value() {
            params.push((
                "ack",
                if ack {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ));
        }
        if self.sort_direction != SortDirection::NewestFirst {
            params.push(("sort", self.sort_direction.route_value().to_string()));
        }
        if let Some(ref tid) = self.thread_filter {
            params.push(("thread", url_encode_component(tid)));
        }

        if params.is_empty() {
            return "/search".to_string();
        }

        let mut out = String::from("/search?");
        for (i, (k, v)) in params.into_iter().enumerate() {
            if i > 0 {
                out.push('&');
            }
            out.push_str(k);
            out.push('=');
            out.push_str(&v);
        }
        out
    }

    fn assistance_hint_line(&self) -> Option<String> {
        let assistance = self.query_assistance.as_ref()?;
        let mut parts = Vec::new();
        if !assistance.applied_filter_hints.is_empty() {
            let applied = assistance
                .applied_filter_hints
                .iter()
                .map(|hint| format!("{}={}", hint.field, hint.value))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("Filters: {applied}"));
        }
        if !assistance.did_you_mean.is_empty() {
            let suggestions = assistance
                .did_you_mean
                .iter()
                .map(|hint| format!("{} -> {}", hint.token, hint.suggested_field))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("Did you mean: {suggestions}"));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" | "))
        }
    }
}

fn validate_query_syntax(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Simple deterministic validation to avoid obviously malformed typed queries.
    let quote_count = trimmed.chars().filter(|c| *c == '"').count();
    if quote_count % 2 == 1 {
        return Some("Unbalanced quotes: close your \"phrase\"".to_string());
    }

    // Bare boolean operators can't yield meaningful results.
    match trimmed.to_ascii_uppercase().as_str() {
        "AND" | "OR" | "NOT" => {
            return Some("Query must include search terms (bare boolean operator)".to_string());
        }
        _ => {}
    }

    None
}

const fn doc_kind_order(kind: DocKind) -> u8 {
    match kind {
        DocKind::Message => 0,
        DocKind::Agent => 1,
        DocKind::Project => 2,
        DocKind::Thread => 3,
    }
}

fn sort_results(results: &mut [ResultEntry], mode: SortDirection) {
    match mode {
        SortDirection::Relevance => results.sort_by(|a, b| {
            let sa = a.score.unwrap_or(f64::INFINITY);
            let sb = b.score.unwrap_or(f64::INFINITY);
            let ord = sa.total_cmp(&sb);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            let ord = doc_kind_order(a.doc_kind).cmp(&doc_kind_order(b.doc_kind));
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            let ta = a.created_ts.unwrap_or(i64::MIN);
            let tb = b.created_ts.unwrap_or(i64::MIN);
            let ord = tb.cmp(&ta); // newest first as a stable tiebreak
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            a.id.cmp(&b.id)
        }),
        SortDirection::NewestFirst => results.sort_by(|a, b| {
            let ta = a.created_ts.unwrap_or(i64::MIN);
            let tb = b.created_ts.unwrap_or(i64::MIN);
            let ord = tb.cmp(&ta);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            let ord = doc_kind_order(a.doc_kind).cmp(&doc_kind_order(b.doc_kind));
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            a.id.cmp(&b.id)
        }),
        SortDirection::OldestFirst => results.sort_by(|a, b| {
            let ta = a.created_ts.unwrap_or(i64::MAX);
            let tb = b.created_ts.unwrap_or(i64::MAX);
            let ord = ta.cmp(&tb);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            let ord = doc_kind_order(a.doc_kind).cmp(&doc_kind_order(b.doc_kind));
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            a.id.cmp(&b.id)
        }),
    }
}

impl Default for SearchCockpitScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl MailScreen for SearchCockpitScreen {
    #[allow(clippy::too_many_lines)]
    fn update(&mut self, event: &Event, state: &TuiSharedState) -> Cmd<MailScreenMsg> {
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            if self.preset_dialog_mode != PresetDialogMode::None {
                match self.preset_dialog_mode {
                    PresetDialogMode::Save => self.handle_save_dialog_key(key),
                    PresetDialogMode::Load => self.handle_load_dialog_key(key),
                    PresetDialogMode::None => {}
                }
                return Cmd::None;
            }
            if key.modifiers.contains(Modifiers::CTRL) {
                match key.code {
                    KeyCode::Char('s') => {
                        self.open_save_preset_dialog();
                        return Cmd::None;
                    }
                    KeyCode::Char('l') => {
                        self.open_load_preset_dialog();
                        return Cmd::None;
                    }
                    _ => {}
                }
            }
        }
        match event {
            Event::Mouse(mouse) => {
                if self.query_help_visible {
                    let popup = query_help_popup_rect(
                        self.last_screen_area.get(),
                        self.last_query_area.get(),
                    );
                    let inside = popup.is_some_and(|rect| point_in_rect(rect, mouse.x, mouse.y));
                    if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) && !inside {
                        self.query_help_visible = false;
                    }
                    // Query help popup traps pointer input while visible.
                    return Cmd::None;
                }
                let split_area = self.last_split_area.get();
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if self.detail_visible()
                            && self.dock.hit_test_border(split_area, mouse.x, mouse.y)
                        {
                            self.dock_drag = DockDragState::Dragging;
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_query_area.get(), mouse.x, mouse.y) {
                            self.focus = Focus::QueryBar;
                            self.query_input.set_focused(true);
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_facet_area.get(), mouse.x, mouse.y) {
                            self.focus = Focus::FacetRail;
                            self.query_input.set_focused(false);
                            let prev = self.active_facet;
                            if self.set_active_facet_from_click(mouse.y)
                                && self.active_facet == prev
                            {
                                self.toggle_active_facet();
                            }
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_results_area.get(), mouse.x, mouse.y) {
                            self.focus = Focus::ResultList;
                            self.query_input.set_focused(false);
                            self.set_cursor_from_results_click(mouse.y);
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_detail_area.get(), mouse.x, mouse.y) {
                            self.focus = Focus::ResultList;
                            self.query_input.set_focused(false);
                            return Cmd::None;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left)
                        if self.dock_drag == DockDragState::Dragging =>
                    {
                        self.dock.drag_to(split_area, mouse.x, mouse.y);
                        return Cmd::None;
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        self.dock_drag = DockDragState::Idle;
                    }
                    MouseEventKind::ScrollDown => {
                        if point_in_rect(self.last_query_area.get(), mouse.x, mouse.y) {
                            self.sort_direction = self.sort_direction.next();
                            self.search_dirty = true;
                            self.search_debounce.clear();
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_facet_area.get(), mouse.x, mouse.y) {
                            self.active_facet = self.active_facet.next();
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_detail_area.get(), mouse.x, mouse.y) {
                            self.scroll_detail_by(1);
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_results_area.get(), mouse.x, mouse.y)
                            && !self.results.is_empty()
                        {
                            self.cursor = (self.cursor + 1).min(self.results.len() - 1);
                            self.detail_scroll.set(0);
                            return Cmd::None;
                        }
                    }
                    MouseEventKind::ScrollUp => {
                        if point_in_rect(self.last_query_area.get(), mouse.x, mouse.y) {
                            self.sort_direction = self.sort_direction.prev();
                            self.search_dirty = true;
                            self.search_debounce.clear();
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_facet_area.get(), mouse.x, mouse.y) {
                            self.active_facet = self.active_facet.prev();
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_detail_area.get(), mouse.x, mouse.y) {
                            self.scroll_detail_by(-1);
                            return Cmd::None;
                        }
                        if point_in_rect(self.last_results_area.get(), mouse.x, mouse.y) {
                            self.cursor = self.cursor.saturating_sub(1);
                            self.detail_scroll.set(0);
                            return Cmd::None;
                        }
                    }
                    _ => {}
                }
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => match self.focus {
                Focus::QueryBar => match key.code {
                    // `?` is reserved for query syntax help while query bar is focused.
                    KeyCode::Char('?') => {
                        self.query_help_visible = true;
                    }
                    // If the query-help popup is open, any key dismisses it.
                    _ if self.query_help_visible => {
                        self.query_help_visible = false;
                        return Cmd::None;
                    }
                    KeyCode::Enter => {
                        // An explicit submit also rechecks archive drift
                        // when an external writer did not notify the TUI.
                        self.db_conn_attempted = false;
                        self.search_dirty = true;
                        self.search_debounce.clear();
                        self.focus = Focus::ResultList;
                        self.query_input.set_focused(false);
                        self.history_cursor = None;
                        self.query_help_visible = false;
                    }
                    KeyCode::Escape => {
                        self.focus = Focus::ResultList;
                        self.query_input.set_focused(false);
                        self.history_cursor = None;
                        self.query_help_visible = false;
                    }
                    KeyCode::Tab => {
                        self.focus = Focus::FacetRail;
                        self.query_input.set_focused(false);
                        self.query_help_visible = false;
                    }
                    KeyCode::Up => {
                        if !self.query_history.is_empty() {
                            let next = match self.history_cursor {
                                None => 0,
                                Some(c) => (c + 1).min(self.query_history.len() - 1),
                            };
                            self.history_cursor = Some(next);
                            self.query_input
                                .set_value(&self.query_history[next].query_text);
                            self.search_dirty = true;
                            self.search_debounce.restart();
                        }
                    }
                    KeyCode::Down => {
                        if let Some(c) = self.history_cursor {
                            if c == 0 {
                                self.history_cursor = None;
                                self.query_input.clear();
                            } else {
                                let next = c - 1;
                                self.history_cursor = Some(next);
                                self.query_input
                                    .set_value(&self.query_history[next].query_text);
                            }
                            self.search_dirty = true;
                            self.search_debounce.restart();
                        }
                    }
                    _ => {
                        let before = self.query_input.value().to_string();
                        self.query_input.handle_event(event);
                        if self.query_input.value() != before {
                            self.search_dirty = true;
                            self.search_debounce.restart();
                            self.history_cursor = None;
                        }
                    }
                },
                Focus::FacetRail => match key.code {
                    KeyCode::Escape | KeyCode::Char('q') | KeyCode::Tab => {
                        self.focus = Focus::ResultList;
                    }
                    KeyCode::Char('/') => {
                        self.focus = Focus::QueryBar;
                        self.query_input.set_focused(true);
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        self.active_facet = self.active_facet.next();
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        self.active_facet = self.active_facet.prev();
                    }
                    KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right => {
                        self.toggle_active_facet();
                    }
                    KeyCode::Left => {
                        match self.active_facet {
                            FacetSlot::Scope => self.cycle_scope(),
                            FacetSlot::DocKind => {
                                self.doc_kind_filter = self.doc_kind_filter.prev();
                            }
                            FacetSlot::Importance => {
                                self.importance_filter = self.importance_filter.next();
                            }
                            FacetSlot::AckStatus => self.ack_filter = self.ack_filter.next(),
                            FacetSlot::SortOrder => {
                                self.sort_direction = self.sort_direction.next();
                            }
                            FacetSlot::FieldScope => self.field_scope = self.field_scope.prev(),
                            FacetSlot::SearchMode => self.search_mode = self.search_mode.prev(),
                            FacetSlot::Explain => self.explain_toggle = self.explain_toggle.next(),
                        }
                        self.search_dirty = true;
                        self.search_debounce.clear();
                    }
                    KeyCode::Char('r') => self.reset_facets(),
                    KeyCode::Char('L') => self.query_lab_visible = !self.query_lab_visible,
                    KeyCode::Char('I') => self.dock.toggle_visible(),
                    KeyCode::Char(']') => self.dock.grow_dock(),
                    KeyCode::Char('[') => self.dock.shrink_dock(),
                    KeyCode::Char('}') => self.dock.cycle_position(),
                    KeyCode::Char('{') => self.dock.cycle_position_prev(),
                    _ => {}
                },
                Focus::ResultList => {
                    if self.handle_json_tree_navigation(key) {
                        return Cmd::None;
                    }
                    match key.code {
                        KeyCode::Char('/') => {
                            self.focus = Focus::QueryBar;
                            self.query_input.set_focused(true);
                        }
                        KeyCode::Tab | KeyCode::Char('f') => self.focus = Focus::FacetRail,
                        KeyCode::Char('j') | KeyCode::Down if !self.results.is_empty() => {
                            self.cursor = (self.cursor + 1).min(self.results.len() - 1);
                            self.detail_scroll.set(0);
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            self.cursor = self.cursor.saturating_sub(1);
                            self.detail_scroll.set(0);
                        }
                        KeyCode::Char('G') | KeyCode::End if !self.results.is_empty() => {
                            self.cursor = self.results.len() - 1;
                            self.detail_scroll.set(0);
                        }
                        KeyCode::Char('g') | KeyCode::Home => {
                            self.cursor = 0;
                            self.detail_scroll.set(0);
                        }
                        KeyCode::Char('d') | KeyCode::PageDown if !self.results.is_empty() => {
                            self.cursor = (self.cursor + 20).min(self.results.len() - 1);
                            self.detail_scroll.set(0);
                        }
                        KeyCode::Char('u') | KeyCode::PageUp => {
                            self.cursor = self.cursor.saturating_sub(20);
                            self.detail_scroll.set(0);
                        }
                        KeyCode::Char('J') => {
                            let previous_mode = self.detail_view_mode.get();
                            self.toggle_detail_view_mode();
                            if previous_mode == DetailViewMode::Markdown
                                && self.detail_view_mode.get() == DetailViewMode::Markdown
                            {
                                self.scroll_detail_by(1);
                            }
                        }
                        KeyCode::Char('K') => self.scroll_detail_by(-1),
                        KeyCode::Char('I') => self.dock.toggle_visible(),
                        KeyCode::Char(']') => self.dock.grow_dock(),
                        KeyCode::Char('[') => self.dock.shrink_dock(),
                        KeyCode::Char('}') => self.dock.cycle_position(),
                        KeyCode::Char('{') => self.dock.cycle_position_prev(),
                        KeyCode::Enter => {
                            if let Some(entry) = self.results.get(self.cursor) {
                                let project = entry.project_slug(state);
                                return Cmd::msg(MailScreenMsg::DeepLink(match entry.doc_kind {
                                    DocKind::Message => DeepLinkTarget::MessageById(entry.id),
                                    DocKind::Agent => {
                                        DeepLinkTarget::AgentByName(entry.title.clone())
                                            .in_project(&project)
                                    }
                                    DocKind::Project => {
                                        DeepLinkTarget::ProjectBySlug(entry.title.clone())
                                    }
                                    DocKind::Thread => entry.thread_id.as_ref().map_or(
                                        DeepLinkTarget::MessageById(entry.id),
                                        |tid| {
                                            DeepLinkTarget::ThreadById(tid.clone())
                                                .in_project(&project)
                                        },
                                    ),
                                }));
                            }
                        }
                        KeyCode::Char('t') => {
                            self.doc_kind_filter = self.doc_kind_filter.next();
                            self.search_dirty = true;
                            self.search_debounce.clear();
                        }
                        KeyCode::Char('i') => {
                            self.importance_filter = self.importance_filter.next();
                            self.search_dirty = true;
                            self.search_debounce.clear();
                        }
                        KeyCode::Char('o') => {
                            if let Some(entry) = self.results.get(self.cursor)
                                && let Some(ref tid) = entry.thread_id
                            {
                                return Cmd::msg(MailScreenMsg::DeepLink(
                                    DeepLinkTarget::ThreadById(tid.clone())
                                        .in_project(&entry.project_slug(state)),
                                ));
                            }
                        }
                        KeyCode::Char('a') => {
                            if let Some(entry) = self.results.get(self.cursor)
                                && let Some(ref agent) = entry.from_agent
                            {
                                return Cmd::msg(MailScreenMsg::DeepLink(
                                    DeepLinkTarget::AgentByName(agent.clone())
                                        .in_project(&entry.project_slug(state)),
                                ));
                            }
                        }
                        KeyCode::Char('T') => {
                            if let Some(entry) = self.results.get(self.cursor)
                                && let Some(ts) = entry.created_ts
                            {
                                return Cmd::msg(MailScreenMsg::DeepLink(
                                    DeepLinkTarget::TimelineAtTime(ts),
                                ));
                            }
                        }
                        KeyCode::Char('L') => {
                            self.query_lab_visible = !self.query_lab_visible;
                        }
                        // Clear all (not Ctrl+C: the shell always takes it)
                        KeyCode::Char('X') => {
                            self.query_input.clear();
                            self.reset_facets();
                            self.results.clear();
                            self.result_rows.clear();
                            self.cursor = 0;
                            self.total_sql_rows = 0;
                            self.search_dirty = false;
                            self.last_search_ms = None;
                            self.highlight_terms.clear();
                            self.guidance = None;
                            self.query_assistance = None;
                            self.last_error = None;
                            self.refresh_detail_cache_generation();
                        }
                        _ => {}
                    }
                }
            },
            _ => {}
        }
        Cmd::None
    }

    fn tick(&mut self, _tick_count: u64, state: &TuiSharedState) {
        // ── Dirty-state gated data ingestion ────────────────────────
        let current_gen = state.data_generation();
        // An archive reconstruction is immutable. Re-evaluate its source on
        // the next user query after a change, never on background ticks.
        if current_gen.db_stats_gen != self.last_data_gen.db_stats_gen
            && self
                .mailbox
                .as_ref()
                .is_some_and(|mailbox| mailbox.db.archive_primary_path.is_some())
        {
            self.db_conn_attempted = false;
        }

        // The poller found the mailbox, or opened it anew.
        if state.terminal_mailbox().is_new_since(&self.tried_source) {
            self.search_dirty = true;
        }

        if self.search_dirty && self.search_debounce.is_ready() {
            self.execute_search(state);
        }
        self.sync_focused_event();

        self.last_data_gen = current_gen;
    }

    fn prefers_fast_tick(&self, _state: &TuiSharedState) -> bool {
        self.search_dirty && self.search_debounce.prefers_fast_tick()
    }

    fn focused_event(&self) -> Option<&crate::tui_events::MailEvent> {
        self.focused_synthetic.as_ref()
    }

    #[allow(clippy::too_many_lines)]
    fn view(&self, frame: &mut Frame<'_>, area: Rect, state: &TuiSharedState) {
        if area.height < 4 || area.width < 30 {
            let tp = crate::tui_theme::TuiThemePalette::current();
            Block::bordered()
                .title("Search")
                .border_type(BorderType::Rounded)
                .border_style(crate::tui_theme::text_meta(&tp))
                .render(area, frame);
            return;
        }

        // Avoid unconditional full-screen wipes here: query/results/detail
        // panes render their own backgrounds, which lowers steady-state
        // overdraw and flashing while tabbing between screens.

        // Layout: query bar (3-4h) + body
        let query_h: u16 = if area.height >= 20 {
            6
        } else if area.height >= 16 {
            5
        } else if area.height >= 6 {
            4
        } else {
            3
        };
        let body_h = area.height.saturating_sub(query_h);

        let query_area = Rect::new(area.x, area.y, area.width, query_h);
        let body_area = Rect::new(area.x, area.y + query_h, area.width, body_h);
        self.last_query_area.set(query_area);
        self.last_screen_area.set(area);

        // Body: facet rail (left) + dock-split content area (results/detail)
        let min_remaining_for_results: u16 = 26;
        let max_facet_w = body_area.width.saturating_sub(min_remaining_for_results);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let computed_facet_w = ((f32::from(body_area.width) * 0.2).round() as u16).clamp(12, 28);
        let facet_w_raw: u16 = if body_area.width <= min_remaining_for_results {
            0
        } else {
            computed_facet_w.min(max_facet_w).min(body_area.width)
        };
        let facet_w = if facet_w_raw < 12 { 0 } else { facet_w_raw };
        let facet_gap = u16::from(facet_w > 0 && body_area.width >= SEARCH_FACET_GAP_THRESHOLD);
        let consumed_w = facet_w.saturating_add(facet_gap).min(body_area.width);
        let facet_area = Rect::new(body_area.x, body_area.y, facet_w, body_area.height);
        let split_area = Rect::new(
            body_area.x.saturating_add(consumed_w),
            body_area.y,
            body_area.width.saturating_sub(consumed_w),
            body_area.height,
        );

        let mut dock = self.dock;
        let mut stacked_fallback = false;
        if split_area.height < SEARCH_DOCK_HIDE_HEIGHT_THRESHOLD {
            dock.visible = false;
        } else if split_area.width < SEARCH_STACKED_WIDTH_THRESHOLD {
            if split_area.height >= SEARCH_STACKED_MIN_HEIGHT {
                stacked_fallback = true;
                dock.visible = true;
                dock.position = DockPosition::Bottom;
                dock.set_ratio(SEARCH_STACKED_DOCK_RATIO);
            } else {
                dock.visible = false;
            }
        }

        let layout_label = if dock.visible {
            if stacked_fallback {
                format!("Stacked {}", dock.state_label())
            } else {
                dock.state_label()
            }
        } else {
            "List only".to_string()
        };
        let telemetry = runtime_telemetry_line(state);
        render_query_bar(
            frame,
            query_area,
            &self.query_input,
            self,
            matches!(self.focus, Focus::QueryBar),
            &layout_label,
            &telemetry,
        );

        self.last_facet_area.set(facet_area);
        if facet_area.width > 0 {
            render_facet_rail(
                frame,
                facet_area,
                self,
                matches!(self.focus, Focus::FacetRail),
            );
            if facet_gap > 0 {
                render_splitter_handle(
                    frame,
                    Rect::new(
                        body_area.x.saturating_add(facet_w),
                        body_area.y,
                        facet_gap,
                        body_area.height,
                    ),
                    true,
                    false,
                );
            }
        }

        self.last_split_area.set(split_area);
        let split = dock.split(split_area);
        let mut primary_area = split.primary;
        let mut detail_area = split.dock;
        if let Some(mut dock_area) = detail_area {
            let split_extent = if dock.position.is_horizontal() {
                split_area.height
            } else {
                split_area.width
            };
            let split_gap = u16::from(split_extent >= SEARCH_SPLIT_GAP_THRESHOLD);
            if split_gap > 0 {
                let splitter_area = match dock.position {
                    DockPosition::Right => {
                        dock_area.x = dock_area.x.saturating_add(split_gap);
                        dock_area.width = dock_area.width.saturating_sub(split_gap);
                        Rect::new(
                            split.primary.x.saturating_add(split.primary.width),
                            split_area.y,
                            split_gap,
                            split_area.height,
                        )
                    }
                    DockPosition::Left => {
                        primary_area.x = primary_area.x.saturating_add(split_gap);
                        primary_area.width = primary_area.width.saturating_sub(split_gap);
                        Rect::new(
                            dock_area.x.saturating_add(dock_area.width),
                            split_area.y,
                            split_gap,
                            split_area.height,
                        )
                    }
                    DockPosition::Bottom => {
                        dock_area.y = dock_area.y.saturating_add(split_gap);
                        dock_area.height = dock_area.height.saturating_sub(split_gap);
                        Rect::new(
                            split_area.x,
                            split.primary.y.saturating_add(split.primary.height),
                            split_area.width,
                            split_gap,
                        )
                    }
                    DockPosition::Top => {
                        primary_area.y = primary_area.y.saturating_add(split_gap);
                        primary_area.height = primary_area.height.saturating_sub(split_gap);
                        Rect::new(
                            split_area.x,
                            dock_area.y.saturating_add(dock_area.height),
                            split_area.width,
                            split_gap,
                        )
                    }
                };
                render_splitter_handle(
                    frame,
                    splitter_area,
                    !dock.position.is_horizontal(),
                    self.dock_drag == DockDragState::Dragging,
                );
            }
            detail_area = if dock_area.width > 0 && dock_area.height > 0 {
                Some(dock_area)
            } else {
                None
            };
        }

        let results_area =
            if facet_area.width == 0 && primary_area.width >= 24 && primary_area.height >= 3 {
                let hint_area = Rect::new(primary_area.x, primary_area.y, primary_area.width, 1);
                render_collapsed_facet_hint(frame, hint_area, self);
                Rect::new(
                    primary_area.x,
                    primary_area.y.saturating_add(1),
                    primary_area.width,
                    primary_area.height.saturating_sub(1),
                )
            } else {
                primary_area
            };
        self.last_results_area.set(results_area);
        self.last_detail_area
            .set(detail_area.unwrap_or(Rect::new(0, 0, 0, 0)));

        self.sync_list_state();
        render_results(
            frame,
            results_area,
            &self.result_rows,
            &mut self.list_state.borrow_mut(),
            self.cursor,
            &self.highlight_terms,
            self.sort_direction,
            matches!(self.focus, Focus::ResultList),
            self.guidance.as_ref(),
            &self.last_list_area,
        );
        if let Some(detail_area) = detail_area {
            let selected_entry = self.results.get(self.cursor);
            let mut json_rows: Option<Vec<crate::tui_markdown::JsonTreeRow>> = None;
            if self.detail_view_mode.get() == DetailViewMode::JsonTree {
                if let Some(entry) = selected_entry {
                    if let Some(body) = entry.full_body.as_deref() {
                        if self.json_tree_state.borrow_mut().sync_body(body) {
                            self.json_tree_state.borrow_mut().clamp_cursor();
                            let rows = self.json_tree_state.borrow().rows();
                            json_rows = Some(rows);
                        } else {
                            self.detail_view_mode.set(DetailViewMode::Markdown);
                            self.detail_scroll.set(0);
                        }
                    } else {
                        self.detail_view_mode.set(DetailViewMode::Markdown);
                        self.detail_scroll.set(0);
                    }
                } else {
                    self.detail_view_mode.set(DetailViewMode::Markdown);
                    self.detail_scroll.set(0);
                }
            }
            // The composed detail owns its body render. Asking for Markdown
            // separately would parse an oversized, deliberately uncached body
            // twice per frame, and would warm it even on a detail-cache hit.
            let rendered_detail = if self.detail_view_mode.get() == DetailViewMode::JsonTree {
                None
            } else {
                selected_entry.map(|entry| self.cached_rendered_detail(entry))
            };
            render_detail(
                frame,
                detail_area,
                selected_entry,
                &self.detail_scroll,
                &self.highlight_terms,
                self.last_diagnostics.as_ref(),
                None,
                rendered_detail
                    .as_ref()
                    .map(|text| (text, &self.wrapped_detail)),
                matches!(self.focus, Focus::ResultList),
                self.detail_view_mode.get(),
                json_rows.as_deref(),
                self.json_tree_state.borrow().cursor(),
                &self.last_detail_max_scroll,
            );
        }

        // Render query help popup LAST so it appears on top of body content
        if self.query_help_visible {
            render_query_help_popup(frame, area, query_area);
        }

        match self.preset_dialog_mode {
            PresetDialogMode::Save => render_save_preset_dialog(
                frame,
                area,
                &self.save_preset_name,
                &self.save_preset_description,
                self.save_preset_field,
            ),
            PresetDialogMode::Load => {
                let names: Vec<String> = self
                    .load_dialog_entries()
                    .iter()
                    .map(LoadDialogEntry::label)
                    .collect();
                render_load_preset_dialog(frame, area, &names, self.load_preset_cursor);
            }
            PresetDialogMode::None => {}
        }
    }

    fn keybindings(&self) -> Vec<HelpEntry> {
        vec![
            HelpEntry {
                key: "/",
                action: "Focus query bar",
            },
            HelpEntry {
                key: "f",
                action: "Focus facet rail",
            },
            HelpEntry {
                key: "Tab",
                action: "Query bar → facets → results",
            },
            HelpEntry {
                key: "j/k",
                action: "Navigate",
            },
            HelpEntry {
                key: "Enter",
                action: "Toggle facet / Deep-link",
            },
            HelpEntry {
                key: "t",
                action: "Cycle doc type",
            },
            HelpEntry {
                key: "i",
                action: "Cycle importance",
            },
            HelpEntry {
                key: "d/u",
                action: "Page down/up",
            },
            HelpEntry {
                key: "J/K",
                action: "Scroll detail",
            },
            HelpEntry {
                key: "I [ ] { }",
                action: "Toggle/resize/reposition split",
            },
            HelpEntry {
                key: "Mouse",
                action: "Click/select, wheel facets/sort, drag split",
            },
            HelpEntry {
                key: "o",
                action: "Open thread",
            },
            HelpEntry {
                key: "a",
                action: "Jump to agent",
            },
            HelpEntry {
                key: "T",
                action: "Timeline at time",
            },
            HelpEntry {
                key: "X",
                action: "Clear all",
            },
            HelpEntry {
                key: "r",
                action: "Reset facets",
            },
            HelpEntry {
                key: "\u{2191}/\u{2193}",
                action: "Query history (in query bar)",
            },
            HelpEntry {
                key: "?",
                action: "Query syntax help (query bar)",
            },
            HelpEntry {
                key: "\"phrase\"",
                action: "Phrase search",
            },
            HelpEntry {
                key: "term*",
                action: "Prefix search",
            },
            HelpEntry {
                key: "AND/OR/NOT",
                action: "Boolean operators",
            },
            HelpEntry {
                key: "NOT term",
                action: "Exclude term",
            },
            HelpEntry {
                key: "L",
                action: "Toggle query lab",
            },
        ]
    }

    fn context_help_tip(&self) -> Option<&'static str> {
        Some("Full-text search across messages. Supports AND, OR, NOT operators.")
    }

    fn consumes_text_input(&self) -> bool {
        matches!(self.focus, Focus::QueryBar) || self.preset_dialog_mode != PresetDialogMode::None
    }

    fn claims_key(&self, key: &ftui::KeyEvent) -> bool {
        // The facet rail returns to the results with Esc, Tab, or q, so there
        // they neither arm quit, switch screens, nor quit the TUI. The result
        // list jumps to the Timeline with T, which the global Shift+T theme
        // cycle would otherwise take; Ctrl+T still cycles the theme anywhere.
        // `/` stays global: the global search focuses this same query bar.
        match self.focus {
            Focus::FacetRail => matches!(
                key.code,
                KeyCode::Escape | KeyCode::Tab | KeyCode::Char('q')
            ),
            Focus::ResultList => {
                key.code == KeyCode::Char('T') && !key.modifiers.contains(Modifiers::CTRL)
            }
            Focus::QueryBar => false,
        }
    }

    fn copyable_content(&self) -> Option<String> {
        let entry = self.results.get(self.cursor)?;
        if self.detail_view_mode.get() == DetailViewMode::JsonTree
            && let Some(body) = entry.full_body.as_ref()
        {
            let mut tree = self.json_tree_state.borrow_mut();
            if tree.sync_body(body) {
                tree.clamp_cursor();
                if let Some(payload) = tree.selected_copy_payload() {
                    return Some(payload);
                }
            }
        }
        Some(entry.full_body.as_ref().map_or_else(
            || {
                if entry.body_preview.is_empty() {
                    entry.title.clone()
                } else {
                    format!("{}\n\n{}", entry.title, entry.body_preview)
                }
            },
            |body| format!("{}\n\n{}", entry.title, body),
        ))
    }

    fn title(&self) -> &'static str {
        "Search"
    }

    fn tab_label(&self) -> &'static str {
        "Find"
    }

    fn receive_deep_link(&mut self, target: &DeepLinkTarget) -> bool {
        let (target, project) = target.scope();
        match target {
            DeepLinkTarget::ThreadById(tid) => {
                // Set thread filter and search
                self.thread_filter = Some(tid.clone());
                self.doc_kind_filter = DocKindFilter::Messages;
                self.search_dirty = true;
                self.search_debounce.clear();
                true
            }
            DeepLinkTarget::SearchFocused(query) => {
                if let Some(project) = project {
                    self.scope_mode = ScopeMode::Project;
                    self.scope_project = None;
                    self.scope_label = None;
                    self.linked_scope = Some(project.to_string());
                }
                self.focus = Focus::QueryBar;
                self.query_input.set_focused(true);
                if !query.is_empty() {
                    self.set_query_text(query);
                    self.search_dirty = true;
                    self.search_debounce.clear();
                }
                true
            }
            _ => false,
        }
    }
}

/// One short-lived search session for a submitted text query. Browsing
/// recent results does not need a runtime, pool or lexical index.
struct UnifiedSearch<'a> {
    text: &'a str,
    pool: mcp_agent_mail_db::DbPool,
    runtime: asupersync::runtime::Runtime,
}

impl<'a> UnifiedSearch<'a> {
    fn new(mailbox: &SearchMailbox, text: &'a str) -> Result<Self, String> {
        let pool = mailbox.query_pool()?;
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .map_err(|e| format!("failed to initialize async runtime: {e}"))?;
        Ok(Self {
            text,
            pool,
            runtime,
        })
    }
}

fn run_unified_search(
    query: &SearchQuery,
    mode: SearchModeFilter,
    search: &UnifiedSearch<'_>,
) -> Result<mcp_agent_mail_db::search_planner::SearchResponse, String> {
    let cx = search
        .runtime
        .request_cx_with_budget(asupersync::Budget::INFINITE);
    let options = SearchOptions {
        scope_ctx: None,
        redaction_policy: None,
        track_telemetry: true,
        search_engine: Some(mode.search_engine()),
        surface: None,
    };
    match search.runtime.block_on(async {
        mcp_agent_mail_db::search_service::execute_search(&cx, &search.pool, query, &options).await
    }) {
        Outcome::Ok(scoped) => Ok(mcp_agent_mail_db::search_planner::SearchResponse {
            results: scoped.results.into_iter().map(|row| row.result).collect(),
            ranking: scoped.ranking,
            next_cursor: scoped.next_cursor,
            explain: scoped.explain,
            assistance: scoped.assistance,
            guidance: scoped.guidance,
            audit: Vec::new(),
        }),
        Outcome::Err(e) => Err(e.to_string()),
        Outcome::Cancelled(_) => Err("request cancelled".to_string()),
        Outcome::Panicked(p) => Err(format!("request panicked: {p}")),
    }
}

fn map_unified_results(
    results: Vec<mcp_agent_mail_db::search_planner::SearchResult>,
    highlight_terms: &[QueryTerm],
) -> Vec<ResultEntry> {
    let highlight_needles = build_highlight_needles(highlight_terms);
    results
        .into_iter()
        .map(|result| map_unified_result(result, highlight_terms, &highlight_needles))
        .collect()
}

fn map_unified_result(
    result: mcp_agent_mail_db::search_planner::SearchResult,
    highlight_terms: &[QueryTerm],
    highlight_needles: &[String],
) -> ResultEntry {
    match result.doc_kind {
        DocKind::Message | DocKind::Thread => {
            map_unified_message_result(result, highlight_terms, highlight_needles)
        }
        DocKind::Agent => ResultEntry {
            id: result.id,
            doc_kind: DocKind::Agent,
            title: result.title,
            body_preview: truncate_str(&collapse_whitespace(&result.body), 120),
            context_snippet: String::new(),
            match_count: 0,
            full_body: None,
            rendered_body: None,
            score: result.score,
            importance: None,
            ack_required: None,
            created_ts: None,
            thread_id: None,
            from_agent: None,
            project_id: result.project_id,
            reason_codes: result.reason_codes,
            score_factors: result.score_factors,
        },
        DocKind::Project => {
            let id = result.id;
            ResultEntry {
                id,
                doc_kind: DocKind::Project,
                title: result.title,
                body_preview: result.body,
                context_snippet: String::new(),
                match_count: 0,
                full_body: None,
                rendered_body: None,
                score: result.score,
                importance: None,
                ack_required: None,
                created_ts: None,
                thread_id: None,
                from_agent: None,
                project_id: result.project_id.or(Some(id)),
                reason_codes: result.reason_codes,
                score_factors: result.score_factors,
            }
        }
    }
}

fn map_unified_message_result(
    result: mcp_agent_mail_db::search_planner::SearchResult,
    highlight_terms: &[QueryTerm],
    highlight_needles: &[String],
) -> ResultEntry {
    let subject_text = collapse_whitespace(&result.title);
    let has_highlight_terms = highlight_terms
        .iter()
        .any(|term| !term.negated && term.text.len() >= 2);
    let (line_cap, char_cap) = if has_highlight_terms {
        (SEARCHABLE_BODY_MAX_LINES, SEARCHABLE_BODY_MAX_CHARS)
    } else {
        (SEARCHABLE_PREVIEW_MAX_LINES, SEARCHABLE_PREVIEW_MAX_CHARS)
    };
    let body_lines = markdown_to_searchable_lines_with_caps(&result.body, line_cap, char_cap);
    let subject_match_count = if has_highlight_terms {
        count_term_matches(&subject_text, highlight_needles)
    } else {
        0
    };
    let body_match_count = if has_highlight_terms {
        count_term_matches_in_lines(&body_lines, highlight_needles)
    } else {
        0
    };
    let match_count = subject_match_count.saturating_add(body_match_count);
    let body_preview_source = if body_lines.is_empty() {
        String::new()
    } else {
        body_lines
            .iter()
            .take(8)
            .map(|line| line.text.clone())
            .collect::<Vec<_>>()
            .join(" ⟫ ")
    };
    let mut preview = if !has_highlight_terms {
        truncate_str(&body_preview_source, 120)
    } else if body_match_count > 0 {
        extract_context_snippet_from_lines(&body_lines, highlight_needles, MAX_SNIPPET_CHARS)
    } else if subject_match_count > 0 {
        let subject_snippet = extract_snippet(&subject_text, highlight_needles, MAX_SNIPPET_CHARS);
        format!("subject: {subject_snippet}")
    } else {
        extract_snippet(&body_preview_source, highlight_needles, MAX_SNIPPET_CHARS)
    };
    if preview.is_empty() {
        preview = truncate_str(&subject_text, 120);
    }
    let body_preview = if body_preview_source.is_empty() {
        truncate_str(&subject_text, 320)
    } else {
        truncate_str(&body_preview_source, 320)
    };

    ResultEntry {
        id: result.id,
        doc_kind: DocKind::Message,
        title: result.title,
        body_preview,
        context_snippet: preview,
        match_count,
        full_body: Some(result.body),
        rendered_body: None,
        score: result.score,
        importance: result.importance,
        ack_required: result.ack_required,
        created_ts: result.created_ts,
        thread_id: result.thread_id,
        from_agent: result.from_agent,
        project_id: result.project_id,
        reason_codes: result.reason_codes,
        score_factors: result.score_factors,
    }
}

fn query_message_rows(
    conn: &DbConn,
    sql: &str,
    params: &[Value],
    highlight_terms: &[QueryTerm],
) -> Result<Vec<ResultEntry>, String> {
    let highlight_needles = build_highlight_needles(highlight_terms);
    conn.query_sync(sql, params)
        .map_err(|e| e.to_string())
        .map(|rows| {
            rows.into_iter()
                .filter_map(|row| {
                    let id: i64 = row.get_named("id").ok()?;
                    let subject: String = row.get_named("subject").unwrap_or_default();
                    let body_md: String = row.get_named("body_md").unwrap_or_default();
                    // Keep row extraction lightweight: defer rich markdown rendering to detail view.
                    let subject_text = collapse_whitespace(&subject);
                    let has_highlight_terms = highlight_terms
                        .iter()
                        .any(|term| !term.negated && term.text.len() >= 2);
                    let (line_cap, char_cap) = if has_highlight_terms {
                        (SEARCHABLE_BODY_MAX_LINES, SEARCHABLE_BODY_MAX_CHARS)
                    } else {
                        (SEARCHABLE_PREVIEW_MAX_LINES, SEARCHABLE_PREVIEW_MAX_CHARS)
                    };
                    let body_lines =
                        markdown_to_searchable_lines_with_caps(&body_md, line_cap, char_cap);
                    let subject_match_count = if has_highlight_terms {
                        count_term_matches(&subject_text, &highlight_needles)
                    } else {
                        0
                    };
                    let body_match_count = if has_highlight_terms {
                        count_term_matches_in_lines(&body_lines, &highlight_needles)
                    } else {
                        0
                    };
                    let match_count = subject_match_count.saturating_add(body_match_count);
                    let body_preview_source = if body_lines.is_empty() {
                        String::new()
                    } else {
                        body_lines
                            .iter()
                            .take(8)
                            .map(|line| line.text.clone())
                            .collect::<Vec<_>>()
                            .join(" ⟫ ")
                    };

                    let mut preview = if !has_highlight_terms {
                        truncate_str(&body_preview_source, 120)
                    } else if body_match_count > 0 {
                        extract_context_snippet_from_lines(
                            &body_lines,
                            &highlight_needles,
                            MAX_SNIPPET_CHARS,
                        )
                    } else if subject_match_count > 0 {
                        let subject_snippet =
                            extract_snippet(&subject_text, &highlight_needles, MAX_SNIPPET_CHARS);
                        format!("subject: {subject_snippet}")
                    } else {
                        extract_snippet(&body_preview_source, &highlight_needles, MAX_SNIPPET_CHARS)
                    };
                    if preview.is_empty() {
                        preview = truncate_str(&subject_text, 120);
                    }
                    let body_preview = if body_preview_source.is_empty() {
                        truncate_str(&subject_text, 320)
                    } else {
                        truncate_str(&body_preview_source, 320)
                    };

                    Some(ResultEntry {
                        id,
                        doc_kind: DocKind::Message,
                        title: subject,
                        body_preview,
                        context_snippet: preview,
                        match_count,
                        full_body: Some(body_md),
                        rendered_body: None,
                        score: row.get_named("score").ok(),
                        importance: row.get_named("importance").ok(),
                        ack_required: row.get_named::<i64>("ack_required").ok().map(|v| v != 0),
                        created_ts: row.get_named("created_ts").ok(),
                        thread_id: row.get_named("thread_id").ok(),
                        from_agent: row
                            .get_named::<String>("from_name")
                            .ok()
                            .map(|value| value.trim().to_string())
                            .filter(|value| !value.is_empty())
                            .or_else(|| Some(UNKNOWN_SENDER_DISPLAY.to_string())),
                        project_id: row.get_named("project_id").ok(),
                        reason_codes: Vec::new(),
                        score_factors: Vec::new(),
                    })
                })
                .collect()
        })
}

fn query_agent_rows(
    conn: &DbConn,
    sql: &str,
    params: &[Value],
) -> Result<Vec<ResultEntry>, String> {
    conn.query_sync(sql, params)
        .map_err(|error| error.to_string())
        .map(|rows| {
            rows.into_iter()
                .filter_map(|row| {
                    let id: i64 = row.get_named("id").ok()?;
                    let name: String = row.get_named("name").unwrap_or_default();
                    let desc: String = row.get_named("task_description").unwrap_or_default();
                    let desc = collapse_whitespace(&desc);
                    Some(ResultEntry {
                        id,
                        doc_kind: DocKind::Agent,
                        title: name,
                        body_preview: truncate_str(&desc, 120),
                        context_snippet: String::new(),
                        match_count: 0,
                        full_body: None,
                        rendered_body: None,
                        score: row.get_named("score").ok(),
                        importance: None,
                        ack_required: None,
                        created_ts: None,
                        thread_id: None,
                        from_agent: None,
                        project_id: row.get_named("project_id").ok(),
                        reason_codes: Vec::new(),
                        score_factors: Vec::new(),
                    })
                })
                .collect()
        })
}

fn query_project_rows(
    conn: &DbConn,
    sql: &str,
    params: &[Value],
) -> Result<Vec<ResultEntry>, String> {
    conn.query_sync(sql, params)
        .map_err(|error| error.to_string())
        .map(|rows| {
            rows.into_iter()
                .filter_map(|row| {
                    let id: i64 = row.get_named("id").ok()?;
                    let slug: String = row.get_named("slug").unwrap_or_default();
                    let human_key: String = row.get_named("human_key").unwrap_or_default();
                    Some(ResultEntry {
                        id,
                        doc_kind: DocKind::Project,
                        title: slug,
                        body_preview: human_key,
                        context_snippet: String::new(),
                        match_count: 0,
                        full_body: None,
                        rendered_body: None,
                        score: row.get_named("score").ok(),
                        importance: None,
                        ack_required: None,
                        created_ts: None,
                        thread_id: None,
                        from_agent: None,
                        project_id: Some(id),
                        reason_codes: Vec::new(),
                        score_factors: Vec::new(),
                    })
                })
                .collect()
        })
}

/// Truncate a string to `max_chars`, adding ellipsis if needed.
fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let char_count = s.chars().count();
    if char_count <= max_chars {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        t.push('\u{2026}');
        t
    }
}

fn truncate_display_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if ftui::text::display_width(s) <= max_width {
        return s.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let budget = max_width - 1;
    for ch in s.chars() {
        let mut buf = [0u8; 4];
        let ch_s = ch.encode_utf8(&mut buf);
        let ch_w = ftui::text::display_width(ch_s);
        if used.saturating_add(ch_w) > budget {
            break;
        }
        out.push(ch);
        used = used.saturating_add(ch_w);
    }
    out.push('…');
    while ftui::text::display_width(out.as_str()) > max_width {
        let _ = out.pop();
        if out.pop().is_none() {
            return "…".to_string();
        }
        out.push('…');
    }
    out
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_space = true; // trim leading whitespace
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[derive(Debug, Clone)]
struct SearchableLine {
    line_no: usize,
    text: String,
}

#[cfg(test)]
fn markdown_to_searchable_lines(markdown: &str) -> Vec<SearchableLine> {
    markdown_to_searchable_lines_with_caps(
        markdown,
        SEARCHABLE_BODY_MAX_LINES,
        SEARCHABLE_BODY_MAX_CHARS,
    )
}

fn markdown_to_searchable_lines_with_caps(
    markdown: &str,
    max_lines: usize,
    max_chars: usize,
) -> Vec<SearchableLine> {
    if markdown.trim().is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut scanned_chars = 0usize;
    for (line_idx, line) in markdown.lines().enumerate() {
        if lines.len() >= max_lines || scanned_chars >= max_chars {
            break;
        }
        scanned_chars = scanned_chars.saturating_add(line.len().saturating_add(1));
        let bounded_line = if line.len() > max_chars {
            let stop = clamp_to_char_boundary(line, max_chars);
            &line[..stop]
        } else {
            line
        };
        // Remove common markdown decoration while preserving semantic content.
        let stripped = bounded_line
            .trim_start_matches(['#', '>', '-', '*', '+', '|', '`'])
            .trim()
            .trim_matches('|')
            .trim();
        if stripped.is_empty() {
            continue;
        }
        // Ignore GFM table separator lines like |---|:---:|.
        if stripped
            .chars()
            .all(|c| matches!(c, '-' | ':' | '|') || c.is_whitespace())
        {
            continue;
        }
        let collapsed = collapse_whitespace(stripped);
        if !collapsed.is_empty() {
            lines.push(SearchableLine {
                line_no: line_idx.saturating_add(1),
                text: collapsed,
            });
        }
    }
    lines
}

fn count_term_matches_in_lines(lines: &[SearchableLine], needles: &[String]) -> usize {
    if needles.is_empty() {
        return 0;
    }
    lines
        .iter()
        .map(|line| {
            let hay = line.text.to_lowercase();
            let mut total = 0usize;
            for needle in needles {
                let mut offset = 0usize;
                while offset < hay.len() {
                    let Some(pos) = hay[offset..].find(needle.as_str()) else {
                        break;
                    };
                    total = total.saturating_add(1);
                    offset = offset.saturating_add(pos.saturating_add(needle.len().max(1)));
                }
            }
            total
        })
        .sum()
}

fn extract_context_snippet_from_lines(
    lines: &[SearchableLine],
    needles: &[String],
    max_chars: usize,
) -> String {
    if lines.is_empty() {
        return String::new();
    }

    let match_line_idx = if needles.is_empty() {
        None
    } else {
        let mut best_idx: Option<usize> = None;
        let mut best_score = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            let hay = line.text.to_lowercase();
            let score = needles
                .iter()
                .map(|needle| {
                    let mut count = 0usize;
                    let mut offset = 0usize;
                    while offset < hay.len() {
                        let Some(pos) = hay[offset..].find(needle.as_str()) else {
                            break;
                        };
                        count += 1;
                        offset = offset.saturating_add(pos.saturating_add(needle.len().max(1)));
                    }
                    count
                })
                .sum::<usize>();
            if score > best_score || (score > 0 && score == best_score) {
                best_score = score;
                best_idx = Some(idx);
            }
        }
        best_idx
    };

    let snippet = match_line_idx.map_or_else(
        || {
            lines
                .iter()
                .take(CONTEXT_NO_HIT_LINES)
                .map(|line| format!("L{}: {}", line.line_no, line.text))
                .collect::<Vec<_>>()
                .join(" ⟫ ")
        },
        |hit_idx| {
            let start = hit_idx.saturating_sub(CONTEXT_HIT_RADIUS_LINES);
            let end = (hit_idx + CONTEXT_HIT_RADIUS_LINES + 1).min(lines.len());
            let segments = lines[start..end]
                .iter()
                .filter(|line| !line.text.is_empty())
                .map(|line| format!("L{}: {}", line.line_no, line.text))
                .collect::<Vec<_>>();
            if segments.is_empty() {
                String::new()
            } else {
                let mut joined = segments.join(" ⟫ ");
                if start > 0 {
                    joined = format!("… {joined}");
                }
                if end < lines.len() {
                    joined.push_str(" ⟫ …");
                }
                joined
            }
        },
    );

    truncate_str(snippet.trim(), max_chars)
}

fn count_term_matches(text: &str, needles: &[String]) -> usize {
    if text.is_empty() || needles.is_empty() {
        return 0;
    }
    let hay = text.to_lowercase();
    let mut total = 0usize;
    for needle in needles {
        let mut offset = 0usize;
        while offset < hay.len() {
            let Some(pos) = hay[offset..].find(needle.as_str()) else {
                break;
            };
            total = total.saturating_add(1);
            offset = offset.saturating_add(pos.saturating_add(needle.len().max(1)));
        }
    }
    total
}

fn url_encode_component(s: &str) -> String {
    // Minimal percent-encoding for deterministic deeplink-style routes.
    // Encodes all bytes outside the unreserved set.
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len() + 8);
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b));
            }
            _ => {
                out.push('%');
                out.push(char::from(HEX[(b >> 4) as usize]));
                out.push(char::from(HEX[(b & 0x0F) as usize]));
            }
        }
    }
    out
}

// ──────────────────────────────────────────────────────────────────────
// Rendering helpers
// ──────────────────────────────────────────────────────────────────────

#[allow(non_snake_case)]
fn FACET_ACTIVE_FG() -> PackedRgba {
    crate::tui_theme::TuiThemePalette::current().status_accent
}
#[allow(non_snake_case)]
fn FACET_LABEL_FG() -> PackedRgba {
    crate::tui_theme::TuiThemePalette::current().text_muted
}
#[allow(non_snake_case)]
fn RESULT_CURSOR_FG() -> PackedRgba {
    crate::tui_theme::TuiThemePalette::current().selection_indicator
}
#[allow(non_snake_case)]
fn ERROR_FG() -> PackedRgba {
    crate::tui_theme::TuiThemePalette::current().severity_error
}
#[allow(non_snake_case)]
fn ACTION_KEY_FG() -> PackedRgba {
    crate::tui_theme::TuiThemePalette::current().severity_ok
}
#[allow(non_snake_case)]
fn QUERY_HELP_BG() -> PackedRgba {
    crate::tui_theme::TuiThemePalette::current().bg_deep
}

#[allow(clippy::too_many_lines)]
fn render_query_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    input: &TextInput,
    screen: &SearchCockpitScreen,
    focused: bool,
    layout_label: &str,
    telemetry: &str,
) {
    let count = screen.results.len();
    let kind_label = screen.doc_kind_filter.label();
    let active_filters = usize::from(screen.thread_filter.is_some())
        + usize::from(screen.importance_filter != ImportanceFilter::Any)
        + usize::from(screen.ack_filter != AckFilter::Any)
        + usize::from(screen.doc_kind_filter != DocKindFilter::Messages)
        + usize::from(screen.scope_mode != ScopeMode::Global)
        + usize::from(screen.field_scope != FieldScope::default());
    let focus_label = if screen.focus == Focus::QueryBar {
        " [EDITING]"
    } else {
        ""
    };
    let thread_label = if screen.thread_filter.is_some() {
        " +thread"
    } else {
        ""
    };

    let title = format!(
        "Search {kind_label} ({count} results, {active_filters} filters){thread_label} [{layout_label}]{focus_label}"
    );

    let tp = crate::tui_theme::TuiThemePalette::current();
    // Not `Block::bordered()`: its padding takes two more rows. The bar is
    // three to six rows high, so the filter and request lines never showed,
    // and on a low terminal the typed text itself had no row.
    let block = Block::new()
        .borders(Borders::ALL)
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)))
        .style(Style::default().bg(tp.panel_bg));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let content_inner = if inner.width > 2 {
        Rect::new(
            inner.x.saturating_add(1),
            inner.y,
            inner.width.saturating_sub(2),
            inner.height,
        )
    } else {
        inner
    };

    let input_area = Rect::new(content_inner.x, content_inner.y, content_inner.width, 1);
    input.render(input_area, frame);

    // Optional hint line when the query bar has extra height.
    if content_inner.height >= 2 {
        let w = content_inner.width as usize;
        let (hint, style) = if screen.db_context_unavailable {
            (
                "Database context unavailable. Check DB URL/project scope and refresh.".to_string(),
                Style::default().fg(ERROR_FG()),
            )
        } else if let Some(err) = screen.last_error.as_ref() {
            (format!("ERR: {err}"), Style::default().fg(ERROR_FG()))
        } else {
            screen
                .last_diagnostics
                .as_ref()
                .filter(|diag| diag.degraded)
                .map_or_else(
                        || {
                            screen.assistance_hint_line().map_or_else(
                                || {
                                    if screen.focus == Focus::QueryBar {
                                        (
                                            "Syntax: \"phrase\" term* AND/OR/NOT | ?: syntax help | Mouse wheel sort + drag split"
                                                .to_string(),
                                            Style::default().fg(FACET_LABEL_FG()),
                                        )
                                    } else {
                                        (
                                            format!("Route: {}", screen.route_string()),
                                            Style::default().fg(FACET_LABEL_FG()),
                                        )
                                    }
                                },
                                |line| (line, Style::default().fg(FACET_LABEL_FG())),
                            )
                        },
                        |diag| {
                            let mut parts = Vec::new();
                            if let Some(mode) = &diag.fallback_mode {
                                parts.push(format!("fallback={mode}"));
                            }
                            if let Some(stage) = &diag.timeout_stage {
                                parts.push(format!("timeout_stage={stage}"));
                            }
                            if let Some(tier) = &diag.budget_tier {
                                parts.push(format!("budget_tier={tier}"));
                            }
                            if let Some(exhausted) = diag.budget_exhausted {
                                parts.push(format!("budget_exhausted={exhausted}"));
                            }
                            if let Some(hint) = &diag.remediation_hint {
                                parts.push(format!("hint={hint}"));
                            }
                            (
                                format!("DEGRADED: {}", parts.join(" | ")),
                                crate::tui_theme::text_warning(&tp),
                            )
                        },
                    )
        };

        let hint_area = Rect::new(content_inner.x, content_inner.y + 1, content_inner.width, 1);
        Paragraph::new(truncate_display_width(&hint, w))
            .style(style)
            .render(hint_area, frame);
    }

    // Chips line: show when query is active or focus is on query bar
    // (progressive disclosure — hidden when browsing results with no query)
    let has_active_query = !screen.query_input.value().trim().is_empty();
    let in_query = matches!(screen.focus, Focus::QueryBar);
    if content_inner.height >= 3 && (has_active_query || in_query) {
        let state_label = if screen.search_dirty {
            if screen.search_debounce.is_ready() {
                "running"
            } else {
                "pending"
            }
        } else {
            "ready"
        };
        let latency_label = screen
            .last_search_ms
            .map_or_else(|| "n/a".to_string(), |ms| format!("{ms}ms"));
        let chips = format!(
            "state:{}  scope:{}  type:{}  sort:{}  terms:{}  sql:{}  latency:{}",
            state_label,
            screen.scope_value_label(),
            screen.doc_kind_filter.label(),
            screen.sort_direction.label(),
            screen.highlight_terms.len(),
            screen.total_sql_rows,
            latency_label,
        );
        let chips_area = Rect::new(content_inner.x, content_inner.y + 2, content_inner.width, 1);
        Paragraph::new(truncate_display_width(&chips, content_inner.width as usize))
            .style(Style::default().fg(RESULT_CURSOR_FG()))
            .render(chips_area, frame);
    }

    if content_inner.height >= 4 && (has_active_query || in_query) {
        let telemetry_area =
            Rect::new(content_inner.x, content_inner.y + 3, content_inner.width, 1);
        Paragraph::new(truncate_display_width(
            telemetry,
            content_inner.width as usize,
        ))
        .style(Style::default().fg(FACET_ACTIVE_FG()))
        .render(telemetry_area, frame);
    }
}

fn render_collapsed_facet_hint(frame: &mut Frame<'_>, area: Rect, screen: &SearchCockpitScreen) {
    if area.width < 16 || area.height == 0 {
        return;
    }
    let tp = crate::tui_theme::TuiThemePalette::current();
    let hint = format!(
        " Facets hidden | type:{} imp:{} sort:{} mode:{} | [f] focus facets",
        screen.doc_kind_filter.label(),
        screen.importance_filter.label(),
        screen.sort_direction.label(),
        screen.search_mode.shown_label(screen.semantic_enabled),
    );
    Paragraph::new(truncate_display_width(&hint, area.width as usize))
        .style(crate::tui_theme::text_hint(&tp))
        .render(area, frame);
}

fn query_help_popup_rect(area: Rect, query_area: Rect) -> Option<Rect> {
    if area.width < 28 || area.height < 6 {
        return None;
    }
    let width = area.width.saturating_sub(2).min(60);
    let height = 12_u16.min(area.height.saturating_sub(2));
    if width < 24 || height < 5 {
        return None;
    }
    let x = area.x + 1;
    // Prefer below query bar, but flip above when there is not enough room.
    let below_y = query_area.y.saturating_add(query_area.height);
    let area_bottom = area.y.saturating_add(area.height);
    let y = if below_y.saturating_add(height) <= area_bottom {
        below_y
    } else if query_area.y >= area.y.saturating_add(height) {
        query_area.y.saturating_sub(height)
    } else {
        area_bottom.saturating_sub(height)
    };
    Some(Rect::new(x, y.max(area.y), width, height))
}

fn render_query_help_popup(frame: &mut Frame<'_>, area: Rect, query_area: Rect) {
    let Some(popup_area) = query_help_popup_rect(area, query_area) else {
        return;
    };
    let tp = crate::tui_theme::TuiThemePalette::current();

    // The block colours its padding but keeps the letters that stood there.
    fill_rect(frame, popup_area, QUERY_HELP_BG());
    let block = Block::bordered()
        .title("Query Syntax Help")
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border))
        .style(Style::default().fg(FACET_LABEL_FG()).bg(QUERY_HELP_BG()));
    let inner = block.inner(popup_area);
    block.render(popup_area, frame);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let text = "AND/OR: error AND deploy\n\
Quotes: \"build failed\"\n\
Prefix: deploy*\n\
NOT: error NOT test\n\
Subject or body only: Field facet (f)\n\
Esc/any key: close";

    Paragraph::new(text)
        .style(Style::default().fg(FACET_LABEL_FG()).bg(QUERY_HELP_BG()))
        .render(inner, frame);
}

#[allow(clippy::too_many_lines)]
fn render_facet_rail(
    frame: &mut Frame<'_>,
    area: Rect,
    screen: &SearchCockpitScreen,
    focused: bool,
) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = pane_block(area)
        .title("Facets")
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let in_rail = screen.focus == Focus::FacetRail;
    let w = inner.width as usize;
    let search_mode = screen.search_mode.shown_label(screen.semantic_enabled);
    let scope = screen.scope_value_label();

    for (i, slot) in FacetSlot::RAIL.into_iter().enumerate() {
        let (label, value): (&str, &str) = match slot {
            FacetSlot::Scope => ("Scope", &*scope),
            FacetSlot::DocKind => ("Doc Type", screen.doc_kind_filter.label()),
            FacetSlot::SearchMode => ("Search Mode", &*search_mode),
            FacetSlot::Importance => ("Importance", screen.importance_filter.label()),
            FacetSlot::AckStatus => ("Ack Required", screen.ack_filter.label()),
            FacetSlot::SortOrder => ("Sort Order", screen.sort_direction.label()),
            FacetSlot::FieldScope => ("Search Field", screen.field_scope.label()),
            FacetSlot::Explain => ("Explain", screen.explain_toggle.label()),
        };

        #[allow(clippy::cast_possible_truncation)] // eight facets
        let y = inner.y + (i as u16) * 2;
        if y >= inner.y + inner.height {
            break;
        }

        let is_active = in_rail && screen.active_facet == slot;
        let marker = if is_active { '>' } else { ' ' };

        let label_style = if is_active {
            Style::default().fg(FACET_ACTIVE_FG()).bg(tp.bg_overlay)
        } else {
            Style::default().fg(FACET_LABEL_FG())
        };

        // Label row
        let label_text = format!("{marker} {label}");
        let label_line = truncate_display_width(&label_text, w);
        let label_area = Rect::new(inner.x, y, inner.width, 1);
        Paragraph::new(label_line)
            .style(label_style)
            .render(label_area, frame);

        // Value row (indented)
        let value_y = y + 1;
        if value_y < inner.y + inner.height {
            let val_text = format!("  [{value}]");
            let val_line = truncate_display_width(&val_text, w);
            let val_area = Rect::new(inner.x, value_y, inner.width, 1);
            let val_style = if is_active {
                Style::default().fg(RESULT_CURSOR_FG()).bg(tp.bg_overlay)
            } else {
                Style::default()
            };
            Paragraph::new(val_line)
                .style(val_style)
                .render(val_area, frame);
        }
    }

    // Thread filter indicator (after 8 facets x 2 rows each = 16)
    if let Some(ref tid) = screen.thread_filter {
        let y = inner.y + 16;
        if y + 1 < inner.y + inner.height {
            let thread_text = format!(
                "  Thread: {}",
                truncate_display_width(tid, w.saturating_sub(10))
            );
            let thread_area = Rect::new(inner.x, y, inner.width, 1);
            Paragraph::new(thread_text)
                .style(Style::default().fg(FACET_ACTIVE_FG()))
                .render(thread_area, frame);
        }
    }

    if screen.query_lab_visible {
        render_query_lab(frame, inner, screen);
    }

    // Help hint at bottom
    let help_y = inner.y + inner.height - 1;
    if help_y > inner.y + 17 {
        let hint = if in_rail {
            "Enter:toggle  wheel:facet  r:reset  L:lab"
        } else {
            "f:facets  L:lab  mouse:click/wheel"
        };
        let hint_area = Rect::new(inner.x, help_y, inner.width, 1);
        Paragraph::new(truncate_display_width(hint, w))
            .style(Style::default().fg(FACET_LABEL_FG()))
            .render(hint_area, frame);
    }
}

fn render_query_lab(frame: &mut Frame<'_>, inner: Rect, screen: &SearchCockpitScreen) {
    if inner.height < 19 || inner.width < 14 {
        return;
    }

    let top = inner.y.saturating_add(18);
    let available_h = inner
        .y
        .saturating_add(inner.height)
        .saturating_sub(top)
        .saturating_sub(1);
    if available_h < 4 {
        return;
    }
    let lab_area = Rect::new(inner.x, top, inner.width, available_h);

    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = Block::bordered()
        .title("Query Lab")
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border_dim))
        .style(Style::default().bg(tp.panel_bg));
    let lab_inner = block.inner(lab_area);
    block.render(lab_area, frame);
    if lab_inner.height == 0 || lab_inner.width == 0 {
        return;
    }

    let mut rows: Vec<String> = Vec::new();
    let q = screen.query_input.value().trim();
    rows.push(format!(
        "q: {}",
        if q.is_empty() {
            "<empty>".to_string()
        } else {
            truncate_str(q, 36)
        }
    ));
    rows.push(format!(
        "route: {}",
        truncate_str(&screen.route_string(), 36)
    ));
    rows.push(format!(
        "terms:{} matches:{}",
        screen.highlight_terms.len(),
        screen.results.len()
    ));
    rows.push(format!(
        "focus:{} sort:{}",
        match screen.focus {
            Focus::QueryBar => "query",
            Focus::FacetRail => "facets",
            Focus::ResultList => "results",
        },
        screen.sort_direction.label()
    ));
    rows.push(format!(
        "exec:{} facet_delta:{} md_renders:{} detail_gen:{}",
        screen.search_exec_count,
        screen.facet_rebuild_count,
        screen.preview_markdown_render_count.get(),
        screen.detail_cache_generation
    ));
    if let Some(diag) = screen
        .last_diagnostics
        .as_ref()
        .filter(|diag| diag.degraded)
    {
        let mut parts = Vec::new();
        if let Some(mode) = &diag.fallback_mode {
            parts.push(format!("fallback={mode}"));
        }
        if let Some(stage) = &diag.timeout_stage {
            parts.push(format!("timeout={stage}"));
        }
        if let Some(tier) = &diag.budget_tier {
            parts.push(format!("budget={tier}"));
        }
        rows.push(format!("degraded: {}", parts.join(" | ")));
    }

    for (idx, row) in rows.into_iter().enumerate() {
        let y = lab_inner.y + u16::try_from(idx).unwrap_or(0);
        if y >= lab_inner.y + lab_inner.height {
            break;
        }
        let line_area = Rect::new(lab_inner.x, y, lab_inner.width, 1);
        let style = if idx == 0 {
            Style::default().fg(RESULT_CURSOR_FG())
        } else {
            Style::default().fg(FACET_LABEL_FG())
        };
        Paragraph::new(truncate_display_width(&row, lab_inner.width as usize))
            .style(style)
            .render(line_area, frame);
    }
}

#[allow(dead_code)]
fn created_time_hms(created_ts: Option<i64>) -> String {
    created_ts
        .map(|ts| {
            let iso = micros_to_iso(ts);
            if iso.len() >= 19 {
                iso[11..19].to_string()
            } else {
                iso
            }
        })
        .unwrap_or_default()
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
struct ResultListRenderCfg<'a> {
    width: usize,
    highlight_terms: &'a [QueryTerm],
    sort_direction: SortDirection,
    meta_style: Style,
    cursor_style: Style,
    snippet_style: Style,
    highlight_style: Style,
}

#[allow(dead_code)]
#[allow(clippy::too_many_lines)]
fn result_entry_line(
    entry: &ResultEntry,
    is_cursor: bool,
    cfg: &ResultListRenderCfg<'_>,
) -> Line<'static> {
    let marker = if is_cursor { '>' } else { ' ' };

    let kind_badge = match entry.doc_kind {
        DocKind::Message => "M",
        DocKind::Agent => "A",
        DocKind::Project => "P",
        DocKind::Thread => "T",
    };

    let imp_badge = match entry.importance.as_deref() {
        Some("urgent") => "!!",
        Some("high") => "!",
        _ => " ",
    };

    let time = created_time_hms(entry.created_ts);
    let proj = entry
        .project_id
        .map_or_else(|| "-".to_string(), |pid| format!("p#{pid}"));

    let score_col = if cfg.sort_direction == SortDirection::Relevance {
        entry
            .score
            .map_or_else(|| "      ".to_string(), |s| format!("{s:>6.2}"))
    } else {
        String::new()
    };

    let mut prefix = if cfg.sort_direction == SortDirection::Relevance {
        format!(
            "{marker} {kind_badge} {imp_badge:>2} {proj} #{:<5} {time:>8} {score_col} ",
            entry.id
        )
    } else {
        format!(
            "{marker} {kind_badge} {imp_badge:>2} {proj} #{:<5} {time:>8} ",
            entry.id
        )
    };

    // Ensure we don't overrun tiny viewports.
    prefix = truncate_display_width(&prefix, cfg.width);
    let remaining = cfg
        .width
        .saturating_sub(ftui::text::display_width(prefix.as_str()));

    let sep_len = RESULTS_SNIPPET_SEP.len();
    let mut include_snippet = !entry.body_preview.is_empty();
    let (title_w, snippet_w) = if include_snippet
        && remaining >= RESULTS_MIN_TITLE_CHARS + sep_len + RESULTS_MIN_SNIPPET_CHARS
    {
        let mut snippet_w = (remaining / 2).min(RESULTS_MAX_SNIPPET_CHARS_IN_LIST);
        // Leave space for the title.
        snippet_w = snippet_w.min(remaining.saturating_sub(RESULTS_MIN_TITLE_CHARS + sep_len));
        let title_w = remaining.saturating_sub(sep_len + snippet_w);
        if title_w < RESULTS_MIN_TITLE_CHARS || snippet_w < RESULTS_MIN_SNIPPET_CHARS {
            include_snippet = false;
            (remaining, 0)
        } else {
            (title_w, snippet_w)
        }
    } else {
        include_snippet = false;
        (remaining, 0)
    };

    let title = truncate_display_width(&entry.title, title_w);
    let snippet_source = if entry.context_snippet.is_empty() {
        entry.body_preview.as_str()
    } else {
        entry.context_snippet.as_str()
    };
    let snippet = if include_snippet {
        truncate_display_width(snippet_source, snippet_w)
    } else {
        String::new()
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    let line_meta_style = if is_cursor {
        cfg.cursor_style
    } else {
        cfg.meta_style
    };
    spans.push(Span::styled(prefix, line_meta_style));
    spans.extend(highlight_spans(
        &title,
        cfg.highlight_terms,
        None,
        cfg.highlight_style,
    ));
    if include_snippet && !snippet.is_empty() && remaining > 0 {
        spans.push(Span::styled(RESULTS_SNIPPET_SEP, cfg.meta_style));
        spans.extend(highlight_spans(
            &snippet,
            cfg.highlight_terms,
            Some(cfg.snippet_style),
            cfg.highlight_style,
        ));
    }

    Line::from_spans(spans)
}

/// Render search results using `VirtualizedList` for O(1) scroll performance.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_results(
    frame: &mut Frame<'_>,
    area: Rect,
    rows: &[SearchResultRow],
    list_state: &mut VirtualizedListState,
    cursor: usize,
    highlight_terms: &[QueryTerm],
    sort_direction: SortDirection,
    focused: bool,
    guidance: Option<&ZeroResultGuidance>,
    drawn_list: &Cell<Rect>,
) {
    drawn_list.set(Rect::new(0, 0, 0, 0));
    // Show match count and search posture in header.
    let title = if rows.is_empty() {
        "Results".to_string()
    } else {
        let count = rows.len();
        let plural = if count == 1 { "match" } else { "matches" };
        let active = cursor.min(count.saturating_sub(1)) + 1;
        format!(
            "Results (active {active}/{count} • {count} {plural} • {} • {} terms)",
            sort_direction.label(),
            highlight_terms.len()
        )
    };
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = pane_block(area)
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)))
        .style(Style::default().bg(tp.panel_bg));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let content = if inner.width > 2 {
        Rect::new(
            inner.x.saturating_add(1),
            inner.y,
            inner.width.saturating_sub(2),
            inner.height,
        )
    } else {
        inner
    };
    if content.height == 0 || content.width == 0 {
        return;
    }

    if rows.is_empty() {
        if let Some(guide) = guidance {
            render_guidance(frame, content, guide, &tp);
        } else {
            Paragraph::new("  No results found.")
                .style(crate::tui_theme::text_hint(&tp))
                .render(content, frame);
        }
        return;
    }

    let mut list_area = content;
    if content.height >= 6 {
        let summary_area = Rect::new(content.x, content.y, content.width, 1);
        let radar_area = Rect::new(content.x, content.y.saturating_add(1), content.width, 1);
        let context_area = Rect::new(content.x, content.y.saturating_add(2), content.width, 1);
        list_area = Rect::new(
            content.x,
            content.y.saturating_add(3),
            content.width,
            content.height.saturating_sub(3),
        );

        let active = cursor.min(rows.len().saturating_sub(1));
        let active_matches = rows[active].entry.match_count;
        let total_matches: usize = rows.iter().map(|row| row.entry.match_count).sum();
        let summary = format!(
            "active:{}  row_matches:{}  total_matches:{}  visible_rows:{}",
            active + 1,
            active_matches,
            total_matches,
            list_area.height,
        );
        Paragraph::new(truncate_display_width(
            &summary,
            summary_area.width as usize,
        ))
        .style(crate::tui_theme::text_hint(&tp))
        .render(summary_area, frame);

        let density = rows
            .iter()
            .take(80)
            .map(|row| {
                if row.entry.match_count == 0 {
                    0.25
                } else {
                    f64::from(u32::try_from(row.entry.match_count).unwrap_or(u32::MAX))
                }
            })
            .collect::<Vec<_>>();
        if !density.is_empty() && radar_area.width > 0 && radar_area.height > 0 {
            Sparkline::new(&density)
                .style(Style::default().fg(tp.status_accent))
                .render(radar_area, frame);
        }

        let entry = &rows[active].entry;
        let snippet_source = if entry.context_snippet.is_empty() {
            entry.body_preview.as_str()
        } else {
            entry.context_snippet.as_str()
        };
        let snippet = if snippet_source.is_empty() {
            "(no contextual snippet)".to_string()
        } else if snippet_source.contains(" ⟫ ") {
            snippet_source
                .split(" ⟫ ")
                .map(str::trim)
                .filter(|segment| !segment.is_empty())
                .take(2)
                .map(|segment| {
                    truncate_display_width(segment, context_area.width.saturating_sub(10) as usize)
                })
                .collect::<Vec<_>>()
                .join("  |  ")
        } else {
            truncate_display_width(
                snippet_source,
                context_area.width.saturating_sub(10) as usize,
            )
        };
        let mut context_spans = vec![Span::styled(
            "context: ".to_string(),
            crate::tui_theme::text_meta(&tp),
        )];
        context_spans.extend(highlight_spans(
            &snippet,
            highlight_terms,
            Some(crate::tui_theme::text_hint(&tp)),
            Style::default().fg(tp.selection_indicator).bold(),
        ));
        Paragraph::new(Text::from_line(Line::from_spans(context_spans)))
            .render(context_area, frame);
    } else if content.height >= 5 {
        let summary_area = Rect::new(content.x, content.y, content.width, 1);
        let radar_area = Rect::new(content.x, content.y.saturating_add(1), content.width, 1);
        list_area = Rect::new(
            content.x,
            content.y.saturating_add(2),
            content.width,
            content.height.saturating_sub(2),
        );

        let active = cursor.min(rows.len().saturating_sub(1));
        let active_matches = rows[active].entry.match_count;
        let total_matches: usize = rows.iter().map(|row| row.entry.match_count).sum();
        let summary = format!(
            "active:{}  row_matches:{}  total_matches:{}  visible_rows:{}",
            active + 1,
            active_matches,
            total_matches,
            list_area.height,
        );
        Paragraph::new(truncate_display_width(
            &summary,
            summary_area.width as usize,
        ))
        .style(crate::tui_theme::text_hint(&tp))
        .render(summary_area, frame);

        let density = rows
            .iter()
            .take(80)
            .map(|row| {
                if row.entry.match_count == 0 {
                    0.25
                } else {
                    f64::from(u32::try_from(row.entry.match_count).unwrap_or(u32::MAX))
                }
            })
            .collect::<Vec<_>>();
        if !density.is_empty() && radar_area.width > 0 && radar_area.height > 0 {
            Sparkline::new(&density)
                .style(Style::default().fg(tp.status_accent))
                .render(radar_area, frame);
        }
    }

    // Render using VirtualizedList for efficient scrolling
    let list = VirtualizedList::new(rows)
        .style(crate::tui_theme::text_primary(&tp))
        .highlight_style(
            Style::default()
                .fg(tp.selection_fg)
                .bg(tp.selection_bg)
                .bold(),
        )
        .show_scrollbar(rows.len() > usize::from(list_area.height));

    list.render(list_area, frame, list_state);
    drawn_list.set(list_area);
}

/// Render zero-result recovery guidance inside the results pane.
fn render_guidance(
    frame: &mut Frame<'_>,
    area: Rect,
    guidance: &ZeroResultGuidance,
    tp: &crate::tui_theme::TuiThemePalette,
) {
    let label_style = crate::tui_theme::text_meta(tp);
    let accent_style = crate::tui_theme::text_accent(tp);
    let value_style = crate::tui_theme::text_primary(tp);

    let mut lines = Vec::new();
    lines.push(Line::styled(format!("  {}", guidance.summary), label_style));
    lines.push(Line::raw(String::new()));

    for (i, suggestion) in guidance.suggestions.iter().enumerate() {
        lines.push(Line::from_spans([
            Span::styled(format!("  {}. ", i + 1), label_style),
            Span::styled(suggestion.label.clone(), accent_style),
        ]));
        if let Some(ref detail) = suggestion.detail {
            lines.push(Line::styled(format!("     {detail}"), value_style));
        }
    }

    let text = Text::from_iter(lines);
    Paragraph::new(text)
        .style(crate::tui_theme::text_primary(tp))
        .render(area, frame);
}

#[allow(clippy::too_many_lines)]
#[allow(clippy::too_many_arguments)]
fn compose_detail_text(
    entry: &ResultEntry,
    highlight_terms: &[QueryTerm],
    diagnostics: Option<&SearchDegradedDiagnostics>,
    rendered_body_override: Option<&Text<'static>>,
    tp: &crate::tui_theme::TuiThemePalette,
    detail_view_mode: DetailViewMode,
    json_rows: Option<&[crate::tui_markdown::JsonTreeRow]>,
    json_cursor: usize,
) -> Text<'static> {
    let label_style = Style::default().fg(FACET_LABEL_FG());
    let highlight_style = Style::default().fg(RESULT_CURSOR_FG()).bold();
    let value_style = crate::tui_theme::text_primary(tp);
    let accent_style = crate::tui_theme::text_accent(tp);

    // Helper: build a label+value line with consistent styling.
    let styled_field = |label: &str, value: String| -> Line {
        Line::from_spans([
            Span::styled(label.to_string(), label_style),
            Span::styled(value, value_style),
        ])
    };

    let mut lines: Vec<Line> = Vec::new();

    let type_label = match entry.doc_kind {
        DocKind::Message => "Message",
        DocKind::Agent => "Agent",
        DocKind::Project => "Project",
        DocKind::Thread => "Thread",
    };
    lines.push(styled_field("Type:       ", type_label.to_string()));

    let mut title_spans: Vec<Span<'static>> = Vec::new();
    title_spans.push(Span::styled("Title:      ".to_string(), label_style));
    title_spans.extend(highlight_spans(
        &entry.title,
        highlight_terms,
        Some(value_style),
        highlight_style,
    ));
    lines.push(Line::from_spans(title_spans));
    lines.push(styled_field("ID:         ", format!("#{}", entry.id)));

    if let Some(ref agent) = entry.from_agent {
        lines.push(Line::from_spans([
            Span::styled("From:       ".to_string(), label_style),
            Span::styled(agent.clone(), accent_style),
        ]));
    }
    if let Some(ref tid) = entry.thread_id {
        lines.push(styled_field("Thread:     ", tid.clone()));
    }
    if let Some(ref imp) = entry.importance {
        let imp_style = match imp.as_str() {
            "urgent" => crate::tui_theme::text_critical(tp),
            "high" => crate::tui_theme::text_warning(tp),
            _ => value_style,
        };
        lines.push(Line::from_spans([
            Span::styled("Importance: ".to_string(), label_style),
            Span::styled(imp.clone(), imp_style),
        ]));
    }
    if let Some(ack) = entry.ack_required {
        let (ack_text, ack_style) = if ack {
            ("required", accent_style)
        } else {
            ("no", value_style)
        };
        lines.push(Line::from_spans([
            Span::styled("Ack:        ".to_string(), label_style),
            Span::styled(ack_text.to_string(), ack_style),
        ]));
    }
    if let Some(ts) = entry.created_ts {
        lines.push(styled_field("Time:       ", micros_to_iso(ts)));
    }
    if let Some(pid) = entry.project_id {
        lines.push(styled_field("Project:    ", format!("#{pid}")));
    }
    if let Some(score) = entry.score {
        lines.push(styled_field("Score:      ", format!("{score:.3}")));
    }

    if !entry.context_snippet.is_empty() {
        lines.push(Line::raw(String::new()));
        lines.push(Line::styled("Context".to_string(), label_style.bold()));
        let match_label = if entry.match_count == 0 {
            "no matched terms".to_string()
        } else if entry.match_count == 1 {
            "1 match".to_string()
        } else {
            format!("{} matches", entry.match_count)
        };
        lines.push(styled_field("Matches:    ", match_label));
        let context_segments = entry
            .context_snippet
            .split(" ⟫ ")
            .map(str::trim)
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>();
        if context_segments.is_empty() {
            let mut snippet_spans: Vec<Span<'static>> = Vec::new();
            snippet_spans.push(Span::styled("Context:    ".to_string(), label_style));
            snippet_spans.extend(highlight_spans(
                &entry.context_snippet,
                highlight_terms,
                Some(value_style),
                highlight_style,
            ));
            lines.push(Line::from_spans(snippet_spans));
        } else {
            for (idx, segment) in context_segments.iter().enumerate() {
                let mut snippet_spans: Vec<Span<'static>> = Vec::new();
                let label = if idx == 0 {
                    "Context:    "
                } else {
                    "            "
                };
                snippet_spans.push(Span::styled(label.to_string(), label_style));
                snippet_spans.extend(highlight_spans(
                    segment,
                    highlight_terms,
                    Some(value_style),
                    highlight_style,
                ));
                lines.push(Line::from_spans(snippet_spans));
            }
        }
    }

    if !entry.reason_codes.is_empty() {
        lines.push(Line::raw(String::new()));
        lines.push(Line::styled("Explain".to_string(), label_style.bold()));
        lines.push(styled_field("Reasons:    ", entry.reason_codes.join(", ")));
        for sf in &entry.score_factors {
            let sign = if sf.contribution >= 0.0 { "+" } else { "" };
            lines.push(Line::from_spans([
                Span::styled("  ".to_string(), label_style),
                Span::styled(
                    format!("{}{:.3}", sign, sf.contribution),
                    if sf.contribution >= 0.0 {
                        accent_style
                    } else {
                        value_style
                    },
                ),
                Span::styled(format!(" {} ", sf.key), label_style),
                Span::styled(sf.summary.clone(), value_style),
            ]));
        }
    }

    if let Some(diag) = diagnostics.filter(|diag| diag.degraded) {
        lines.push(Line::raw(String::new()));
        lines.push(Line::styled(
            "Degraded Mode".to_string(),
            label_style.bold(),
        ));
        if let Some(mode) = &diag.fallback_mode {
            lines.push(styled_field("Fallback:   ", mode.clone()));
        }
        if let Some(stage) = &diag.timeout_stage {
            lines.push(styled_field("Timeout:    ", stage.clone()));
        }
        if let Some(tier) = &diag.budget_tier {
            lines.push(styled_field("Budget:     ", format!("tier={tier}")));
        }
        if let Some(exhausted) = diag.budget_exhausted {
            lines.push(styled_field(
                "BudgetExh:  ",
                if exhausted { "true" } else { "false" }.to_string(),
            ));
        }
        if let Some(hint) = &diag.remediation_hint {
            lines.push(styled_field("Hint:       ", hint.clone()));
        }
    }

    lines.push(Line::raw(String::new()));
    if detail_view_mode == DetailViewMode::JsonTree {
        lines.push(Line::styled("JSON Tree".to_string(), label_style.bold()));
        if let Some(rows) = json_rows {
            for (idx, row) in rows.iter().enumerate() {
                lines.push(json_tree_line(row, idx == json_cursor));
            }
        } else {
            lines.push(Line::styled(
                "No valid JSON payload on this result.".to_string(),
                crate::tui_theme::text_hint(tp),
            ));
        }
    } else if let Some(rendered) = rendered_body_override.or(entry.rendered_body.as_ref()) {
        lines.push(Line::styled("Body".to_string(), label_style.bold()));
        lines.extend(rendered.lines().iter().cloned());
    } else if let Some(ref body) = entry.full_body {
        lines.push(Line::styled("Body".to_string(), label_style.bold()));
        let theme = crate::tui_theme::markdown_theme();
        let rendered = tui_markdown::render_body(body, &theme);
        lines.extend(rendered.lines().iter().cloned());
    } else {
        lines.push(Line::styled("Preview".to_string(), label_style.bold()));
        let theme = crate::tui_theme::markdown_theme();
        let rendered = tui_markdown::render_body(&entry.body_preview, &theme);
        lines.extend(rendered.lines().iter().cloned());
    }

    Text::from_lines(lines)
}

/// The detail of one hit, wrapped for one width. Wrapping a large message costs far more than drawing the part in view.
struct WrappedDetail {
    text: Arc<Text<'static>>,
    width: u16,
    lines: Vec<Line<'static>>,
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    entry: Option<&ResultEntry>,
    scroll: &Cell<usize>,
    highlight_terms: &[QueryTerm],
    diagnostics: Option<&SearchDegradedDiagnostics>,
    rendered_body_override: Option<&Text<'static>>,
    rendered_detail: Option<(&Arc<Text<'static>>, &RefCell<Option<WrappedDetail>>)>,
    focused: bool,
    detail_view_mode: DetailViewMode,
    json_rows: Option<&[crate::tui_markdown::JsonTreeRow]>,
    json_cursor: usize,
    max_scroll_cell: &Cell<usize>,
) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = pane_block(area)
        .title("Detail")
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)))
        .style(Style::default().bg(tp.panel_bg));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let (content_inner, scrollbar_area) = if inner.width > 6 {
        (
            Rect::new(
                inner.x,
                inner.y,
                inner.width.saturating_sub(1),
                inner.height,
            ),
            Some(Rect::new(
                inner.x + inner.width.saturating_sub(1),
                inner.y,
                1,
                inner.height,
            )),
        )
    } else {
        (inner, None)
    };

    let hint_area = if content_inner.width > 2 && content_inner.height > 2 {
        Rect::new(
            content_inner.x.saturating_add(1),
            content_inner.y.saturating_add(1),
            content_inner.width.saturating_sub(2),
            content_inner.height.saturating_sub(1),
        )
    } else if content_inner.width > 2 {
        Rect::new(
            content_inner.x.saturating_add(1),
            content_inner.y,
            content_inner.width.saturating_sub(2),
            content_inner.height,
        )
    } else {
        content_inner
    };

    let Some(entry) = entry else {
        Paragraph::new("Select a result to view details.")
            .style(crate::tui_theme::text_hint(&tp))
            .render(hint_area, frame);
        return;
    };

    // Reserve 1 row for action bar at bottom.
    let action_bar_h: u16 = 1;
    let content_h = content_inner.height.saturating_sub(action_bar_h);
    let mut content_area = Rect::new(
        content_inner.x,
        content_inner.y,
        content_inner.width,
        content_h,
    );
    if content_area.width > 2 {
        content_area = Rect::new(
            content_area.x.saturating_add(1),
            content_area.y,
            content_area.width.saturating_sub(2),
            content_area.height,
        );
    }
    if content_area.height > 1 {
        content_area = Rect::new(
            content_area.x,
            content_area.y.saturating_add(1),
            content_area.width,
            content_area.height.saturating_sub(1),
        );
    }
    let action_area = Rect::new(
        content_inner.x,
        content_inner.y + content_h,
        content_inner.width,
        action_bar_h,
    );
    if content_h == 0 {
        render_action_bar(frame, action_area, entry);
        return;
    }

    let wrap = |text: &Text<'static>| {
        // The tree ends the text: counting back from there finds its selected row.
        let selected_row = json_rows
            .filter(|_| detail_view_mode == DetailViewMode::JsonTree)
            .and_then(|rows| (text.lines().len() + json_cursor).checked_sub(rows.len()));
        let mut lines = Vec::new();
        let mut marked = None;
        for (idx, line) in text.lines().iter().enumerate() {
            if selected_row == Some(idx) {
                marked = Some(lines.len());
            }
            push_wrapped(&mut lines, line, content_area.width);
        }
        (lines, marked)
    };
    let mut guard;
    let composed;
    let (lines, marked) = if let Some((text, wrapped)) = rendered_detail {
        guard = wrapped.borrow_mut();
        if guard
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(&old.text, text) || old.width != content_area.width)
        {
            *guard = Some(WrappedDetail {
                text: Arc::clone(text),
                width: content_area.width,
                lines: wrap(text).0,
            });
        }
        let lines = guard
            .as_ref()
            .map_or(&[][..], |detail| detail.lines.as_slice());
        (lines, None)
    } else {
        composed = wrap(&compose_detail_text(
            entry,
            highlight_terms,
            diagnostics,
            rendered_body_override,
            &tp,
            detail_view_mode,
            json_rows,
            json_cursor,
        ));
        (composed.0.as_slice(), composed.1)
    };
    let total = lines.len();
    let visible = usize::from(content_area.height.max(1));
    let max_scroll = total.saturating_sub(visible);
    max_scroll_cell.set(max_scroll);
    let position = marked
        .map_or_else(
            || scroll.get(),
            |line| scroll_to_show(scroll.get(), line, json_cursor == 0, visible),
        )
        .min(max_scroll);
    scroll.set(position);

    Paragraph::new(Text::from_lines(
        lines.iter().skip(position).take(visible).cloned(),
    ))
    .style(crate::tui_theme::text_primary(&tp))
    .wrap(ftui::text::WrapMode::None)
    .render(content_area, frame);

    if let Some(bar_area) = scrollbar_area {
        render_vertical_scrollbar(frame, bar_area, position, visible, total, focused);
    }

    // Contextual action bar.
    render_action_bar(frame, action_area, entry);
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn render_vertical_scrollbar(
    frame: &mut Frame<'_>,
    area: Rect,
    scroll: usize,
    visible: usize,
    total: usize,
    focused: bool,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let tp = crate::tui_theme::TuiThemePalette::current();
    let track_style = crate::tui_theme::text_disabled(&tp);
    let thumb_style = Style::default()
        .fg(if focused {
            tp.selection_indicator
        } else {
            tp.status_accent
        })
        .bold();

    let rows = usize::from(area.height);
    let mut lines = Vec::with_capacity(rows);
    if total <= visible || rows == 0 {
        lines.extend((0..rows).map(|_| Line::styled("\u{2502}", track_style)));
    } else {
        let thumb_len = ((visible as f32 / total as f32) * rows as f32)
            .ceil()
            .max(1.0) as usize;
        let max_start = rows.saturating_sub(thumb_len);
        let denom = total.saturating_sub(visible).max(1) as f32;
        let thumb_start = ((scroll as f32 / denom) * max_start as f32).round() as usize;
        for row in 0..rows {
            if row >= thumb_start && row < thumb_start + thumb_len {
                lines.push(Line::styled("\u{2588}", thumb_style));
            } else {
                lines.push(Line::styled("\u{2502}", track_style));
            }
        }
    }
    Paragraph::new(Text::from_lines(lines)).render(area, frame);
}

/// Render a contextual action bar showing available deep-link keys.
fn render_action_bar(frame: &mut Frame<'_>, area: Rect, entry: &ResultEntry) {
    if area.width < 10 || area.height == 0 {
        return;
    }
    let tp = crate::tui_theme::TuiThemePalette::current();
    fill_rect(frame, area, tp.panel_bg);
    let key_style = Style::default().fg(ACTION_KEY_FG()).bold();
    let label_style = Style::default().fg(FACET_LABEL_FG());

    let mut spans: Vec<Span<'static>> = Vec::new();

    // Enter always available
    spans.push(Span::styled("Enter".to_string(), key_style));
    spans.push(Span::styled(" Open  ".to_string(), label_style));

    if entry.thread_id.is_some() {
        spans.push(Span::styled("o".to_string(), key_style));
        spans.push(Span::styled(" Thread  ".to_string(), label_style));
    }
    if entry.from_agent.is_some() {
        spans.push(Span::styled("a".to_string(), key_style));
        spans.push(Span::styled(" Agent  ".to_string(), label_style));
    }
    if entry.created_ts.is_some() {
        spans.push(Span::styled("T".to_string(), key_style));
        spans.push(Span::styled(" Timeline  ".to_string(), label_style));
    }
    spans.push(Span::styled("J/K".to_string(), key_style));
    spans.push(Span::styled(" Scroll".to_string(), label_style));

    let line = Line::from_spans(spans);
    Paragraph::new(Text::from_lines(vec![line])).render(area, frame);
}

/// Compute a centered viewport range for scrolling.
#[allow(dead_code)]
fn viewport_range(total: usize, visible: usize, cursor: usize) -> (usize, usize) {
    if total <= visible {
        return (0, total);
    }
    let half = visible / 2;
    let start = if cursor <= half {
        0
    } else if cursor + half >= total {
        total.saturating_sub(visible)
    } else {
        cursor - half
    };
    let end = (start + visible).min(total);
    (start, end)
}

fn runtime_telemetry_line(state: &TuiSharedState) -> String {
    let counters = state.request_counters();
    // Server faults only (5xx), matching the dashboard "Error %" tile.
    let err = counters.status_5xx;
    let spark_raw = state.sparkline_snapshot();
    let spark = crate::tui_screens::dashboard::render_sparkline(&spark_raw, 12);
    let sparkline = if spark.is_empty() {
        "......".to_string()
    } else {
        spark
    };
    let prefix = format!(
        "req:{} ok:{} err:{} avg:{}ms",
        counters.total,
        counters.status_2xx,
        err,
        state.avg_latency_ms()
    );
    format!("{prefix} spark:{sparkline}")
}

/// Returns `true` if the point `(x, y)` is inside the rectangle.
const fn point_in_rect(area: Rect, x: u16, y: u16) -> bool {
    x >= area.x
        && x < area.x.saturating_add(area.width)
        && y >= area.y
        && y < area.y.saturating_add(area.height)
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use ftui_harness::buffer_to_text;
    use std::time::Duration;

    fn write_archive_message(
        storage_root: &std::path::Path,
        thread_id: &str,
        subject: &str,
        body: &str,
    ) {
        let project_dir = storage_root.join("projects").join("ahead-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        let message_dir = project_dir.join("messages").join("2026").join("04");
        std::fs::create_dir_all(&agent_dir).expect("create agent dir");
        std::fs::create_dir_all(&message_dir).expect("create message dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"ahead-project","human_key":"/ahead-project","created_at":0}"#,
        )
        .expect("write project metadata");
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"agent_name":"Alice","program":"coder","model":"test","registered_ts":"2026-04-01T00:00:00Z"}"#,
        )
        .expect("write agent profile");
        std::fs::write(
            message_dir.join("2026-04-01T12-00-00Z__search__1.md"),
            format!(
                r#"---json
{{
  "id": 1,
  "thread_id": "{thread_id}",
  "from": "Alice",
  "to": ["Bob"],
  "subject": "{subject}",
  "importance": "normal",
  "created_ts": "2026-04-01T12:00:00Z"
}}
---

{body}
"#
            ),
        )
        .expect("write canonical message");
    }

    #[test]
    fn screen_defaults() {
        let screen = SearchCockpitScreen::new();
        assert_eq!(screen.focus, Focus::ResultList);
        assert_eq!(screen.doc_kind_filter, DocKindFilter::Messages);
        assert_eq!(screen.importance_filter, ImportanceFilter::Any);
        assert_eq!(screen.ack_filter, AckFilter::Any);
        assert_eq!(screen.sort_direction, SortDirection::NewestFirst);
        assert!(screen.results.is_empty());
        assert!(screen.search_dirty);
        assert!(screen.thread_filter.is_none());
        assert!(screen.last_error.is_none());
    }

    #[test]
    fn typed_search_requests_fast_ticks_until_its_elapsed_deadline_is_served() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = SearchCockpitScreen::new();
        screen.search_dirty = false;
        screen.focus = Focus::QueryBar;
        screen.query_input.set_focused(true);
        assert!(!screen.prefers_fast_tick(&state));

        // An incomplete phrase exercises real query validation without
        // requiring a database just to verify the UI scheduling contract.
        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('"'))), &state);
        assert!(screen.prefers_fast_tick(&state));
        let now = Instant::now();
        let deadline = screen.search_debounce.deadline.unwrap();
        assert!(deadline <= now + Duration::from_millis(120));
        screen.search_debounce.deadline = Some(Instant::now() + Duration::from_secs(60));
        screen.tick(100_000, &state);
        assert_eq!(
            screen.search_exec_count, 0,
            "ticks cannot consume a deadline"
        );

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('a'))), &state);
        assert!(
            screen.prefers_fast_tick(&state),
            "new input replaces backoff"
        );
        screen.search_debounce.deadline = Some(Instant::now());
        screen.tick(100_001, &state);
        assert_eq!(screen.search_exec_count, 1);
        assert_eq!(screen.last_query, "\"a");
        assert!(
            screen
                .last_error
                .as_deref()
                .unwrap()
                .contains("Unbalanced quotes")
        );
        assert!(!screen.prefers_fast_tick(&state));

        // Twenty 500 ms idle ticks cover ten seconds of quiescent scheduling.
        for tick in 100_002..100_022 {
            screen.tick(tick, &state);
            assert!(!screen.prefers_fast_tick(&state));
        }
        assert_eq!(
            screen.search_exec_count, 1,
            "idle ticks never repeat the query"
        );
    }

    #[test]
    fn search_recovery_delay_keeps_idle_cadence_and_enter_bypasses_it() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = SearchCockpitScreen::new();
        screen.search_debounce.defer_for(Duration::from_secs(5));
        assert!(!screen.prefers_fast_tick(&state));
        screen.tick(100_000, &state);
        assert_eq!(screen.search_exec_count, 0);

        screen.focus = Focus::QueryBar;
        screen.query_input.set_focused(true);
        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Enter)), &state);
        assert!(screen.search_debounce.is_ready());
        assert!(screen.prefers_fast_tick(&state));
    }

    #[test]
    fn derive_tui_diagnostics_detects_rerank_timeout() {
        let explain = mcp_agent_mail_db::search_planner::QueryExplain {
            method: "hybrid_v3".to_string(),
            normalized_query: Some("x".to_string()),
            used_like_fallback: false,
            facet_count: 1,
            facets_applied: vec!["rerank_outcome:timeout".to_string()],
            sql: "SELECT 1".to_string(),
            scope_policy: "unrestricted".to_string(),
            denied_count: 0,
            redacted_count: 0,
        };
        let diagnostics = derive_tui_degraded_diagnostics(Some(&explain), SearchModeFilter::Auto)
            .expect("diagnostics");
        assert!(diagnostics.degraded);
        assert_eq!(diagnostics.fallback_mode.as_deref(), Some("rerank_timeout"));
    }

    #[test]
    fn derive_tui_diagnostics_none_without_signals() {
        let diagnostics = derive_tui_degraded_diagnostics(None, SearchModeFilter::Semantic);
        assert!(diagnostics.is_none());
    }

    #[test]
    fn doc_kind_filter_cycles() {
        let mut f = DocKindFilter::Messages;
        f = f.next();
        assert_eq!(f, DocKindFilter::Agents);
        f = f.next();
        assert_eq!(f, DocKindFilter::Projects);
        f = f.next();
        assert_eq!(f, DocKindFilter::All);
        f = f.next();
        assert_eq!(f, DocKindFilter::Messages);
    }

    #[test]
    fn doc_kind_prev_cycles() {
        let mut f = DocKindFilter::Messages;
        f = f.prev();
        assert_eq!(f, DocKindFilter::All);
        f = f.prev();
        assert_eq!(f, DocKindFilter::Projects);
    }

    #[test]
    fn importance_filter_cycles() {
        let mut f = ImportanceFilter::Any;
        f = f.next();
        assert_eq!(f, ImportanceFilter::Urgent);
        f = f.next();
        assert_eq!(f, ImportanceFilter::High);
        f = f.next();
        assert_eq!(f, ImportanceFilter::Normal);
        f = f.next();
        assert_eq!(f, ImportanceFilter::Any);
    }

    #[test]
    fn ack_filter_cycles() {
        let mut f = AckFilter::Any;
        f = f.next();
        assert_eq!(f, AckFilter::Required);
        f = f.next();
        assert_eq!(f, AckFilter::NotRequired);
        f = f.next();
        assert_eq!(f, AckFilter::Any);
    }

    #[test]
    fn run_unified_search_uses_archive_snapshot_when_live_db_is_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage_root = dir.path().join("storage");
        let db_path = dir.path().join("search-stale.sqlite3");
        write_archive_message(
            &storage_root,
            "thread-search-only",
            "Archive-only search result",
            "archive-search-token",
        );

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        drop(conn);

        let query = SearchQuery {
            text: "archive-search-token".to_string(),
            doc_kind: DocKind::Message,
            limit: Some(10),
            ..Default::default()
        };
        let source = crate::TerminalMailbox::Unwatched {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&db_path),
            storage_root,
        };
        let mailbox = SearchMailbox::open(source, "search test").unwrap().unwrap();
        let session = UnifiedSearch::new(&mailbox, &query.text).unwrap();
        assert_ne!(
            session.pool.sqlite_path(),
            session.pool.search_identity_path()
        );
        assert_eq!(
            session.pool.search_identity_path(),
            mailbox.db.primary_sqlite_path()
        );
        let response =
            run_unified_search(&query, SearchModeFilter::Auto, &session).expect("search response");
        assert!(
            response
                .results
                .iter()
                .any(|result| result.thread_id.as_deref() == Some("thread-search-only")),
            "unified search should query the archive-backed snapshot when the live db is stale"
        );
    }

    #[test]
    fn search_all_kinds_keeps_one_archive_source_and_drops_foreign_scope_ids() {
        let dir = tempfile::tempdir().unwrap();
        let config = mcp_agent_mail_core::Config {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                &dir.path().join("missing.sqlite3"),
            ),
            storage_root: dir.path().join("first"),
            ..Default::default()
        };
        write_archive_message(&config.storage_root, "first", "Alice update", "Alice");
        let state = TuiSharedState::new(&config);
        let mut screen = SearchCockpitScreen::new();
        screen.doc_kind_filter = DocKindFilter::All;
        screen.query_input.set_value("Alice");
        screen.tick(1, &state);
        assert_eq!(screen.last_error, None);
        let first = screen.mailbox.as_ref().unwrap().db.sqlite_path.clone();
        assert!(
            screen
                .results
                .iter()
                .any(|row| row.doc_kind == DocKind::Agent)
        );
        let project = screen
            .results
            .iter()
            .find(|row| row.doc_kind == DocKind::Message)
            .and_then(|row| row.project_id)
            .expect("message from the same archive");
        assert!(!dir.path().join("missing.sqlite3").exists());

        screen.scope_mode = ScopeMode::Project;
        screen.scope_project = Some(project);
        screen.search_dirty = true;
        screen.tick(2, &state);
        assert_eq!(screen.last_error, None);
        assert_eq!(screen.mailbox.as_ref().unwrap().db.sqlite_path, first);
        assert!(!screen.results.is_empty());
        assert!(
            screen
                .results
                .iter()
                .all(|row| row.project_id == Some(project))
        );

        // The new archive can contain an unrelated project at the same ID.
        let other = dir.path().join("second");
        write_archive_message(&other, "second", "Alice update", "Alice");
        let mut cfg = state.config_snapshot();
        cfg.storage_root = other.display().to_string();
        state.update_config_snapshot(cfg);
        screen.search_dirty = true;
        screen.tick(3, &state);
        assert_eq!(screen.scope_mode, ScopeMode::Project);
        assert_eq!(screen.scope_project, None);
        assert!(
            screen
                .last_error
                .as_deref()
                .unwrap()
                .contains("needs a project")
        );
        assert!(screen.results.is_empty());
        assert!(screen.focused_event().is_none());
        assert!(screen.query_history.is_empty());
        assert!(!screen.prefers_fast_tick(&state));
    }

    #[test]
    fn search_screen_uses_live_metadata_db_when_results_conn_uses_archive_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage_root = dir.path().join("storage");
        let db_path = dir.path().join("search-stale.sqlite3");
        write_archive_message(
            &storage_root,
            "thread-search-only",
            "Archive-only search result",
            "archive-search-token",
        );

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql())
            .expect("init full schema");
        let existing_recipe_id = insert_recipe(
            &conn,
            &SearchRecipe {
                name: "Existing Recipe".to_string(),
                query_text: "seed".to_string(),
                ..Default::default()
            },
        )
        .expect("insert recipe");
        let seed_history_query = "seed history".to_string();
        insert_history(
            &conn,
            &QueryHistoryEntry {
                query_text: seed_history_query.clone(),
                executed_ts: now_micros().saturating_sub(1),
                ..Default::default()
            },
        )
        .expect("insert history");
        drop(conn);

        let config = mcp_agent_mail_core::Config {
            database_url: format!("sqlite:///{}", db_path.display()),
            storage_root,
            ..mcp_agent_mail_core::Config::default()
        };
        let state = crate::tui_bridge::TuiSharedState::new(&config);

        let mut screen = SearchCockpitScreen::new();
        screen.query_input.set_value("archive-search-token");
        screen.execute_search(&state);

        assert!(
            screen.mailbox.as_ref().unwrap().db.uses_archive_snapshot(),
            "search results should use an archive-backed snapshot when the live db is stale"
        );
        assert_eq!(
            screen.metadata_database_url, config.database_url,
            "search metadata operations must remain bound to the live configured database"
        );
        assert!(
            screen
                .results
                .iter()
                .any(|result| result.thread_id.as_deref() == Some("thread-search-only")),
            "search results should include the archive-only thread"
        );
        assert!(
            screen
                .saved_recipes
                .iter()
                .any(|recipe| recipe.id == Some(existing_recipe_id)),
            "saved recipes should load from the live configured db"
        );
        assert!(
            screen
                .query_history
                .iter()
                .any(|entry| entry.query_text == seed_history_query),
            "query history should load from the live configured db"
        );

        screen.save_current_as_recipe("New Recipe", "");
        let existing_recipe = screen
            .saved_recipes
            .iter()
            .find(|recipe| recipe.id == Some(existing_recipe_id))
            .cloned()
            .expect("existing recipe");
        screen.load_recipe(&existing_recipe);

        let live_conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("reopen db");
        let live_recipes = list_recipes(&live_conn).expect("list recipes");
        let live_history = list_recent_history(&live_conn, 10).expect("list history");
        assert!(
            live_recipes
                .iter()
                .any(|recipe| recipe.name == "New Recipe"),
            "new recipes should persist into the live configured db"
        );
        assert!(
            live_recipes
                .iter()
                .any(|recipe| recipe.id == Some(existing_recipe_id) && recipe.use_count >= 1),
            "loading a recipe should touch the live configured db"
        );
        assert!(
            live_history
                .iter()
                .any(|entry| entry.query_text == "archive-search-token"),
            "query history writes should persist into the live configured db"
        );
        drop(live_conn);

        // Re-saving under the same name replaces that saved search (the web
        // UI lists each recipe as a link) instead of adding a duplicate.
        screen.query_input.set_value("revised query");
        screen.save_current_as_recipe("New Recipe", "revised");
        let named = |name: &str| {
            let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("reopen db");
            list_recipes(&conn)
                .expect("list recipes")
                .into_iter()
                .filter(|recipe| recipe.name == name)
                .collect::<Vec<_>>()
        };
        let saved = named("New Recipe");
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert_eq!(saved[0].query_text, "revised query");
        assert_eq!(saved[0].description, "revised");

        // The Load dialog offers it (no preset of that name exists), Enter
        // applies it, and Del removes the saved search from the mailbox.
        screen.query_input.set_value("something else");
        screen.preset_dialog_mode = PresetDialogMode::Load;
        let entries = screen.load_dialog_entries();
        let row = entries
            .iter()
            .position(|entry| entry.label() == "New Recipe (saved search)")
            .expect("saved search row");
        screen.load_preset_cursor = row;
        screen.handle_load_dialog_key(&ftui::KeyEvent::new(KeyCode::Enter));
        assert_eq!(screen.query_input.value(), "revised query");
        screen.preset_dialog_mode = PresetDialogMode::Load;
        screen.load_preset_cursor = row;
        screen.handle_load_dialog_key(&ftui::KeyEvent::new(KeyCode::Delete));
        let ids: Vec<Option<i64>> = named("New Recipe").iter().map(|r| r.id).collect();
        assert_eq!(ids, [] as [Option<i64>; 0]);
    }

    #[test]
    fn sort_direction_cycles() {
        let mut d = SortDirection::NewestFirst;
        d = d.next();
        assert_eq!(d, SortDirection::OldestFirst);
        d = d.next();
        assert_eq!(d, SortDirection::Relevance);
        d = d.next();
        assert_eq!(d, SortDirection::NewestFirst);
    }

    #[test]
    fn sort_direction_prev_cycles() {
        let mut d = SortDirection::NewestFirst;
        d = d.prev();
        assert_eq!(d, SortDirection::Relevance);
        d = d.prev();
        assert_eq!(d, SortDirection::OldestFirst);
        d = d.prev();
        assert_eq!(d, SortDirection::NewestFirst);
    }

    #[test]
    fn facet_slot_cycles() {
        let mut s = FacetSlot::Scope;
        s = s.next();
        assert_eq!(s, FacetSlot::DocKind);
        s = s.next();
        assert_eq!(s, FacetSlot::SearchMode);
        s = s.next();
        assert_eq!(s, FacetSlot::Importance);
        s = s.next();
        assert_eq!(s, FacetSlot::AckStatus);
        s = s.next();
        assert_eq!(s, FacetSlot::SortOrder);
        s = s.next();
        assert_eq!(s, FacetSlot::FieldScope);
        s = s.next();
        assert_eq!(s, FacetSlot::Explain);
        s = s.next();
        assert_eq!(s, FacetSlot::Scope);
    }

    #[test]
    fn facet_slot_prev_cycles() {
        let mut s = FacetSlot::DocKind;
        s = s.prev();
        assert_eq!(s, FacetSlot::Scope);
        s = s.prev();
        assert_eq!(s, FacetSlot::Explain);
        s = s.prev();
        assert_eq!(s, FacetSlot::FieldScope);
        s = s.prev();
        assert_eq!(s, FacetSlot::SortOrder);
        s = s.prev();
        assert_eq!(s, FacetSlot::AckStatus);
        s = s.prev();
        assert_eq!(s, FacetSlot::Importance);
    }

    #[test]
    fn viewport_range_small() {
        assert_eq!(viewport_range(5, 10, 0), (0, 5));
        assert_eq!(viewport_range(5, 10, 4), (0, 5));
    }

    #[test]
    fn viewport_range_centered() {
        let (start, end) = viewport_range(100, 20, 50);
        assert!(start <= 50);
        assert!(end > 50);
        assert_eq!(end - start, 20);
    }

    #[test]
    fn viewport_range_at_end() {
        let (start, end) = viewport_range(100, 20, 99);
        assert_eq!(end, 100);
        assert_eq!(start, 80);
    }

    #[test]
    fn truncate_str_short() {
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn truncate_str_long() {
        let result = truncate_str("hello world", 5);
        assert_eq!(result.chars().count(), 5); // 4 chars + 1 ellipsis char
        assert!(result.ends_with('\u{2026}'));
    }

    #[test]
    fn validate_query_syntax_rejects_unbalanced_quotes() {
        let err = validate_query_syntax("\"oops");
        assert!(err.is_some());
        assert!(err.unwrap().contains("Unbalanced quotes"));
    }

    #[test]
    fn validate_query_syntax_rejects_bare_boolean() {
        assert!(validate_query_syntax("AND").is_some());
        assert!(validate_query_syntax("or").is_some());
        assert!(validate_query_syntax("Not").is_some());
    }

    #[test]
    fn execute_search_invalid_query_tracks_execs_and_facet_changes() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = SearchCockpitScreen::new();
        screen.query_input.set_value("AND");

        screen.execute_search(&state);
        assert_eq!(screen.search_exec_count, 1);
        assert_eq!(screen.facet_rebuild_count, 0);

        screen.importance_filter = ImportanceFilter::Urgent;
        screen.execute_search(&state);
        assert_eq!(screen.search_exec_count, 2);
        assert_eq!(screen.facet_rebuild_count, 1);
    }

    #[test]
    fn route_string_is_deterministic_and_encoded() {
        let mut screen = SearchCockpitScreen::new();
        screen.query_input.set_value("hello world");
        screen.doc_kind_filter = DocKindFilter::All;
        screen.importance_filter = ImportanceFilter::Urgent;
        screen.ack_filter = AckFilter::Required;
        screen.sort_direction = SortDirection::Relevance;
        screen.thread_filter = Some("t-1".to_string());
        assert_eq!(
            screen.route_string(),
            "/search?q=hello%20world&type=all&imp=urgent&ack=1&sort=relevance&thread=t-1"
        );
    }

    #[test]
    fn query_bar_renders_error_hint_line() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = SearchCockpitScreen::new();
        screen.query_input.set_value("\"oops");
        screen.last_error = validate_query_syntax(screen.query_input.value());

        // The hint line is the second row of the bar.
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(100, 24, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 100, 24), &state);
        let text = buffer_to_text(&frame.buffer);
        assert!(text.contains("ERR:"), "expected ERR line, got:\n{text}");
        assert!(
            text.contains("Unbalanced quotes"),
            "expected validation error, got:\n{text}"
        );
    }

    #[test]
    fn query_bar_renders_query_assistance_hint_line() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = SearchCockpitScreen::new();
        screen.query_input.set_value("form:BlueLake thread:br-123");
        screen.query_assistance = Some(parse_query_assistance(screen.query_input.value()));

        // The hint line is the second row of the bar.
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(100, 24, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 100, 24), &state);
        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Did you mean:"),
            "expected assistance hint, got:\n{text}"
        );
        assert!(
            text.contains("thread=br-123"),
            "expected applied filter hint, got:\n{text}"
        );
    }

    #[test]
    fn reset_facets_clears_all() {
        let mut screen = SearchCockpitScreen::new();
        screen.doc_kind_filter = DocKindFilter::Agents;
        screen.importance_filter = ImportanceFilter::Urgent;
        screen.ack_filter = AckFilter::Required;
        screen.sort_direction = SortDirection::Relevance;
        screen.thread_filter = Some("t1".to_string());
        screen.search_dirty = false;

        screen.reset_facets();

        assert_eq!(screen.doc_kind_filter, DocKindFilter::Messages);
        assert_eq!(screen.importance_filter, ImportanceFilter::Any);
        assert_eq!(screen.ack_filter, AckFilter::Any);
        assert_eq!(screen.sort_direction, SortDirection::NewestFirst);
        assert!(screen.thread_filter.is_none());
        assert!(screen.search_dirty);
    }

    #[test]
    fn capital_x_clears_query_and_refreshes_results_immediately() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::ResultList;
        screen.query_input.set_value("urgent");
        screen.results.push(ResultEntry {
            id: 1,
            doc_kind: DocKind::Message,
            title: "stale result".to_string(),
            body_preview: String::new(),
            context_snippet: String::new(),
            match_count: 0,
            full_body: None,
            rendered_body: None,
            score: None,
            importance: None,
            ack_required: None,
            created_ts: None,
            thread_id: None,
            from_agent: None,
            project_id: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
        });
        screen.search_dirty = true;

        // X, not Ctrl+C: the shell owns Ctrl+C, so it never reaches a screen.
        let clear = Event::Key(ftui::KeyEvent::new(KeyCode::Char('X')));
        let _ = screen.update(&clear, &state);

        assert_eq!(screen.query_input.value(), "");
        assert!(screen.results.is_empty());
        assert!(!screen.search_dirty);
    }

    #[test]
    fn toggle_active_facet_doc_kind() {
        let mut screen = SearchCockpitScreen::new();
        screen.active_facet = FacetSlot::DocKind;
        screen.search_dirty = false;
        screen.toggle_active_facet();
        assert_eq!(screen.doc_kind_filter, DocKindFilter::Agents);
        assert!(screen.search_dirty);
    }

    #[test]
    fn toggle_active_facet_importance() {
        let mut screen = SearchCockpitScreen::new();
        screen.active_facet = FacetSlot::Importance;
        screen.toggle_active_facet();
        assert_eq!(screen.importance_filter, ImportanceFilter::Urgent);
    }

    #[test]
    fn screen_consumes_text_when_query_focused() {
        let mut screen = SearchCockpitScreen::new();
        assert!(!screen.consumes_text_input());
        screen.focus = Focus::QueryBar;
        assert!(screen.consumes_text_input());
        screen.focus = Focus::FacetRail;
        assert!(!screen.consumes_text_input());
    }

    #[test]
    fn capital_x_clears_query_and_facets_from_the_result_list() {
        let mut screen = SearchCockpitScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        screen.query_input.set_value("deploy");
        screen.search_mode = SearchModeFilter::Hybrid;
        assert_eq!(screen.focus, Focus::ResultList);
        // Ctrl+C never reaches a screen (the shell owns it), so X clears.
        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('X'))), &state);
        assert_eq!(screen.query_input.value(), "");
        assert_eq!(screen.search_mode, SearchModeFilter::default());
    }

    #[test]
    fn facet_rail_claims_its_exit_keys_and_the_result_list_claims_only_timeline_t() {
        let mut screen = SearchCockpitScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let exits = [KeyCode::Escape, KeyCode::Tab, KeyCode::Char('q')];
        let shift_t = ftui::KeyEvent::new(KeyCode::Char('T')).with_modifiers(Modifiers::SHIFT);
        let ctrl_shift_t = shift_t.with_modifiers(Modifiers::CTRL | Modifiers::SHIFT);
        // The result list leaves Esc (quit confirmation), Tab (next screen),
        // and q (quit) to the shell, but takes T for its Timeline jump; Ctrl+T
        // still cycles the theme.
        assert_eq!(screen.focus, Focus::ResultList);
        for code in exits {
            assert!(!screen.claims_key(&ftui::KeyEvent::new(code)), "{code:?}");
        }
        assert!(screen.claims_key(&shift_t));
        assert!(screen.claims_key(&ftui::KeyEvent::new(KeyCode::Char('T'))));
        assert!(!screen.claims_key(&ctrl_shift_t));

        // `f` enters the facet rail, where each exit key returns to the
        // results instead, and the claim drops once it has. Shift+T stays the
        // theme cycle there.
        let f = Event::Key(ftui::KeyEvent::new(KeyCode::Char('f')));
        for code in exits {
            screen.update(&f, &state);
            assert_eq!(screen.focus, Focus::FacetRail);
            assert!(!screen.claims_key(&shift_t));
            assert!(screen.claims_key(&ftui::KeyEvent::new(code)), "{code:?}");
            screen.update(&Event::Key(ftui::KeyEvent::new(code)), &state);
            assert_eq!(screen.focus, Focus::ResultList, "{code:?}");
            assert!(!screen.claims_key(&ftui::KeyEvent::new(code)), "{code:?}");
        }

        // The query bar takes text, so it needs no claims at all.
        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('/'))), &state);
        assert_eq!(screen.focus, Focus::QueryBar);
        assert!(!screen.claims_key(&shift_t));
        for code in exits {
            assert!(!screen.claims_key(&ftui::KeyEvent::new(code)), "{code:?}");
        }
    }

    #[test]
    fn screen_title_and_label() {
        let screen = SearchCockpitScreen::new();
        assert_eq!(screen.title(), "Search");
        assert_eq!(screen.tab_label(), "Find");
    }

    #[test]
    fn deep_link_thread_sets_filter() {
        let mut screen = SearchCockpitScreen::new();
        let handled = screen.receive_deep_link(&DeepLinkTarget::ThreadById("t-123".to_string()));
        assert!(handled);
        assert_eq!(screen.thread_filter.as_deref(), Some("t-123"));
        assert!(screen.search_dirty);
    }

    #[test]
    fn a_link_searches_a_thread_in_its_project_only() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        let conn = mailbox.connect();
        conn.execute_raw(
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, \
             importance, created_ts) VALUES \
             (4, 2, 3, 'plan', 'station plan', 'body four', 'normal', 1700000180000000);
             INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (4, 3, 'to');",
        )
        .expect("the same thread id in the other project");
        mcp_agent_mail_db::close_db_conn(conn, "two projects test");
        mailbox.publish();
        let mut screen = SearchCockpitScreen::new();
        let search = || DeepLinkTarget::SearchFocused("thread:plan".to_string());
        for (link, projects) in [
            (search(), vec![1, 1, 2]),
            (search().in_project("harbour"), vec![1, 1]),
            (search().in_project("station"), vec![2]),
        ] {
            assert!(screen.receive_deep_link(&link));
            mailbox.tick_until(&mut screen, &link.label(), |screen| !screen.search_dirty);
            assert_eq!(screen.last_error, None);
            let mut found: Vec<_> = screen
                .results
                .iter()
                .filter_map(|row| row.project_id)
                .collect();
            found.sort_unstable();
            assert_eq!(found, projects, "{}", link.label());
        }
        assert_eq!(screen.scope_value_label(), "Project: station");
        // Words typed after following the link refine it.
        screen.query_input.insert_text(" second");
        assert_eq!(screen.query_input.value(), "thread:plan second");

        // An unknown project is said, not searched for everywhere.
        assert!(screen.receive_deep_link(&search().in_project("nowhere")));
        mailbox.tick_until(&mut screen, "the refusal", |screen| {
            screen.last_error.is_some()
        });
        assert!(screen.results.is_empty());
    }

    #[test]
    fn deep_link_other_ignored() {
        let mut screen = SearchCockpitScreen::new();
        assert!(!screen.receive_deep_link(&DeepLinkTarget::MessageById(1)));
    }

    #[test]
    fn build_query_includes_facets() {
        let mut screen = SearchCockpitScreen::new();
        screen.importance_filter = ImportanceFilter::High;
        screen.ack_filter = AckFilter::Required;
        screen.thread_filter = Some("t-1".to_string());
        let q = screen.build_query();
        assert_eq!(q.importance, vec![Importance::High]);
        assert_eq!(q.ack_required, Some(true));
        assert_eq!(q.thread_id.as_deref(), Some("t-1"));
    }

    #[test]
    fn each_sort_asks_the_backend_for_its_own_order() {
        let mut screen = SearchCockpitScreen::new();
        for (sort, ranking) in [
            (SortDirection::NewestFirst, RankingMode::Recency),
            (SortDirection::OldestFirst, RankingMode::Oldest),
            (SortDirection::Relevance, RankingMode::Relevance),
        ] {
            screen.sort_direction = sort;
            assert_eq!(screen.build_query().ranking, ranking, "{sort:?}");
        }
    }

    #[test]
    fn screen_renders_without_panic() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = SearchCockpitScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 40, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 40), &state);
    }

    #[test]
    fn screen_renders_narrow_without_panic() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = SearchCockpitScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(50, 20, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 50, 20), &state);
    }

    #[test]
    fn narrow_tall_layout_keeps_detail_visible_with_stacked_fallback() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = SearchCockpitScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(50, 20, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 50, 20), &state);

        let detail = screen.last_detail_area.get();
        let results = screen.last_results_area.get();
        assert!(
            detail.width > 0 && detail.height > 0,
            "stacked fallback should keep detail pane visible at 50x20"
        );
        assert_eq!(detail.width, results.width);
        assert!(detail.y > results.y);
    }

    #[test]
    fn narrow_short_layout_hides_detail_when_too_short_for_stack() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = SearchCockpitScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(50, 14, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 50, 14), &state);

        assert_eq!(screen.last_detail_area.get(), Rect::new(0, 0, 0, 0));
    }

    #[test]
    fn facet_rail_collapses_when_width_too_small_for_useful_rail() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = SearchCockpitScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(34, 20, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 34, 20), &state);

        assert_eq!(screen.last_facet_area.get().width, 0);
    }

    #[test]
    fn screen_renders_tiny_without_panic() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = SearchCockpitScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(10, 3, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 10, 3), &state);
    }

    #[test]
    fn keybindings_nonempty() {
        let screen = SearchCockpitScreen::new();
        assert!(!screen.keybindings().is_empty());
    }

    #[test]
    fn a_click_picks_the_hit_and_the_facet_drawn_under_the_mouse() {
        const FACETS: [(&str, FacetSlot); 8] = [
            ("Scope", FacetSlot::Scope),
            ("Doc Type", FacetSlot::DocKind),
            ("Search Mode", FacetSlot::SearchMode),
            ("Importance", FacetSlot::Importance),
            ("Ack Required", FacetSlot::AckStatus),
            ("Sort Order", FacetSlot::SortOrder),
            ("Search Field", FacetSlot::FieldScope),
            ("Explain", FacetSlot::Explain),
        ];
        // What a person reads in one row of `area`.
        fn shown(text: &str, area: Rect, y: u16) -> String {
            let row = text.lines().nth(usize::from(y)).unwrap_or_default();
            row.chars()
                .skip(usize::from(area.x))
                .take(usize::from(area.width))
                .collect()
        }
        fn click(x: u16, y: u16) -> Event {
            Event::Mouse(ftui::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                x,
                y,
                modifiers: Modifiers::empty(),
            })
        }

        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        // Screen areas of terminals with 120x40, 100x30, 80x16 and 40x10.
        for (width, height, facets_drawn) in [(120, 38, 8), (100, 28, 8), (80, 14, 3), (40, 8, 1)] {
            let mut screen = SearchCockpitScreen::new();
            screen.results = (0..40)
                .map(|id| {
                    let mut entry = make_msg_entry();
                    entry.id = id;
                    // Short enough to be readable in the narrowest list.
                    entry.title = format!("#{id:02}");
                    entry.created_ts = None;
                    entry
                })
                .collect();
            screen.rebuild_result_rows();
            screen.cursor = 35; // the list has scrolled
            let mut pool = ftui::GraphemePool::new();
            let mut frame = ftui::Frame::new(width, height, &mut pool);
            screen.view(&mut frame, Rect::new(0, 0, width, height), &state);
            let text = buffer_to_text(&frame.buffer);

            let results = screen.last_results_area.get();
            let mut hits = 0;
            for y in results.y..results.bottom() {
                let row = shown(&text, results, y);
                let hit: Option<usize> = row
                    .split_once('#')
                    .and_then(|(_, number)| number.get(..2)?.parse().ok());
                screen.cursor = 0;
                let _ = screen.update(&click(results.x + 3, y), &state);
                assert_eq!(
                    screen.cursor,
                    hit.unwrap_or(0),
                    "{width}x{height} row {y}:\n{text}"
                );
                hits += usize::from(hit.is_some());
            }
            assert!(hits >= 2, "{width}x{height} shows {hits} hits:\n{text}");

            let rail = screen.last_facet_area.get();
            let mut drawn = 0;
            for (label, slot) in FACETS {
                // A narrow rail cuts long labels: "Search Mo…".
                let Some(y) = (rail.y + 1..rail.bottom()).find(|&y| {
                    let row = shown(&text, rail, y);
                    let name = row.trim_matches([' ', '│', '>', '…']);
                    !name.is_empty() && label.starts_with(name)
                }) else {
                    continue;
                };
                drawn += 1;
                // The label and the value below it. A facet that is not active
                // yet only becomes active.
                for row in [y, y + 1] {
                    screen.active_facet = slot.next();
                    let _ = screen.update(&click(rail.x + 3, row), &state);
                    assert_eq!(
                        screen.active_facet, slot,
                        "{width}x{height} {label}:\n{text}"
                    );
                }
            }
            assert_eq!(drawn, facets_drawn, "{width}x{height}:\n{text}");
        }
    }

    #[test]
    fn importance_filter_string() {
        assert!(ImportanceFilter::Any.filter_string().is_none());
        assert_eq!(
            ImportanceFilter::Urgent.filter_string().as_deref(),
            Some("urgent")
        );
        assert_eq!(
            ImportanceFilter::High.filter_string().as_deref(),
            Some("high")
        );
    }

    #[test]
    fn ack_filter_value() {
        assert!(AckFilter::Any.filter_value().is_none());
        assert_eq!(AckFilter::Required.filter_value(), Some(true));
        assert_eq!(AckFilter::NotRequired.filter_value(), Some(false));
    }

    #[test]
    fn scope_mode_cycles_through_facet_toggle() {
        let mut screen = SearchCockpitScreen::new();
        screen.active_facet = FacetSlot::Scope;
        assert_eq!(screen.scope_mode, ScopeMode::Global);

        screen.toggle_active_facet();
        assert_eq!(screen.scope_mode, ScopeMode::Project);
        assert!(screen.search_dirty);

        screen.toggle_active_facet();
        assert_eq!(screen.scope_mode, ScopeMode::Product);

        screen.toggle_active_facet();
        assert_eq!(screen.scope_mode, ScopeMode::Global);
    }

    #[test]
    fn facet_slot_scope_cycles() {
        let mut s = FacetSlot::Scope;
        s = s.next();
        assert_eq!(s, FacetSlot::DocKind);
        s = s.prev();
        assert_eq!(s, FacetSlot::Scope);
        s = s.prev();
        assert_eq!(s, FacetSlot::Explain);
    }

    #[test]
    fn field_scope_cycles_correctly() {
        let mut fs = FieldScope::SubjectAndBody;
        fs = fs.next();
        assert_eq!(fs, FieldScope::SubjectOnly);
        fs = fs.next();
        assert_eq!(fs, FieldScope::BodyOnly);
        fs = fs.next();
        assert_eq!(fs, FieldScope::SubjectAndBody);
    }

    #[test]
    fn field_scope_prev_cycles_correctly() {
        let mut fs = FieldScope::SubjectAndBody;
        fs = fs.prev();
        assert_eq!(fs, FieldScope::BodyOnly);
        fs = fs.prev();
        assert_eq!(fs, FieldScope::SubjectOnly);
        fs = fs.prev();
        assert_eq!(fs, FieldScope::SubjectAndBody);
    }

    #[test]
    fn search_mode_filter_cycles() {
        let mut m = SearchModeFilter::Auto;
        m = m.next();
        assert_eq!(m, SearchModeFilter::Lexical);
        m = m.next();
        assert_eq!(m, SearchModeFilter::Semantic);
        m = m.next();
        assert_eq!(m, SearchModeFilter::Hybrid);
        m = m.next();
        assert_eq!(m, SearchModeFilter::Auto);
    }

    #[test]
    fn search_mode_filter_prev_cycles() {
        let mut m = SearchModeFilter::Auto;
        m = m.prev();
        assert_eq!(m, SearchModeFilter::Hybrid);
        m = m.prev();
        assert_eq!(m, SearchModeFilter::Semantic);
        m = m.prev();
        assert_eq!(m, SearchModeFilter::Lexical);
        m = m.prev();
        assert_eq!(m, SearchModeFilter::Auto);
    }

    #[test]
    fn search_mode_label_names_the_engine_that_runs() {
        // With the semantic switch off, an explicit semantic or hybrid
        // choice runs lexical and says so; Auto and Lexical are honest as is.
        for mode in [SearchModeFilter::Semantic, SearchModeFilter::Hybrid] {
            assert_eq!(
                mode.shown_label(false),
                format!("{} (lexical)", mode.label())
            );
        }
        assert_eq!(SearchModeFilter::Auto.shown_label(false), "Auto");
        assert_eq!(SearchModeFilter::Lexical.shown_label(false), "Lexical");
        // Switched on, the label depends on whether the build has the tier.
        let (semantic, hybrid) = if SEMANTIC_TIER_COMPILED {
            ("Semantic", "Hybrid")
        } else {
            ("Semantic (not built)", "Hybrid (lexical)")
        };
        assert_eq!(SearchModeFilter::Semantic.shown_label(true), semantic);
        assert_eq!(SearchModeFilter::Hybrid.shown_label(true), hybrid);
    }

    #[test]
    fn explain_toggle_cycles() {
        let mut e = ExplainToggle::Off;
        assert!(!e.is_on());
        e = e.next();
        assert_eq!(e, ExplainToggle::On);
        assert!(e.is_on());
        e = e.next();
        assert_eq!(e, ExplainToggle::Off);
    }

    #[test]
    fn field_scope_is_a_search_parameter_not_a_query_prefix() {
        assert_eq!(
            FieldScope::SubjectAndBody.text_fields(),
            TextFieldScope::SubjectAndBody
        );
        assert_eq!(
            FieldScope::SubjectOnly.text_fields(),
            TextFieldScope::Subject
        );
        assert_eq!(FieldScope::BodyOnly.text_fields(), TextFieldScope::Body);
    }

    #[test]
    fn toggle_active_facet_field_scope() {
        let mut screen = SearchCockpitScreen::new();
        screen.active_facet = FacetSlot::FieldScope;
        screen.search_dirty = false;
        screen.toggle_active_facet();
        assert_eq!(screen.field_scope, FieldScope::SubjectOnly);
        assert!(screen.search_dirty);
    }

    #[test]
    fn reset_facets_clears_field_scope() {
        let mut screen = SearchCockpitScreen::new();
        screen.field_scope = FieldScope::BodyOnly;
        screen.reset_facets();
        assert_eq!(screen.field_scope, FieldScope::SubjectAndBody);
    }

    #[test]
    fn reset_facets_clears_scope() {
        let mut screen = SearchCockpitScreen::new();
        screen.scope_mode = ScopeMode::Product;
        screen.reset_facets();
        assert_eq!(screen.scope_mode, ScopeMode::Global);
    }

    #[test]
    fn route_string_includes_scope() {
        let mut screen = SearchCockpitScreen::new();
        screen.query_input.set_value("test");
        screen.scope_mode = ScopeMode::Project;
        let route = screen.route_string();
        assert!(route.contains("scope=project"), "route was: {route}");
    }

    #[test]
    fn route_string_omits_default_scope() {
        let mut screen = SearchCockpitScreen::new();
        screen.query_input.set_value("test");
        screen.scope_mode = ScopeMode::Global;
        let route = screen.route_string();
        assert!(!route.contains("scope="), "route was: {route}");
    }

    #[test]
    fn history_cursor_resets_on_enter() {
        let mut screen = SearchCockpitScreen::new();
        screen.history_cursor = Some(3);
        screen.focus = Focus::QueryBar;

        let enter = Event::Key(ftui::KeyEvent {
            code: KeyCode::Enter,
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&enter, &state);

        assert!(screen.history_cursor.is_none());
        assert_eq!(screen.focus, Focus::ResultList);
    }

    #[test]
    fn history_cursor_resets_on_escape() {
        let mut screen = SearchCockpitScreen::new();
        screen.history_cursor = Some(1);
        screen.focus = Focus::QueryBar;

        let esc = Event::Key(ftui::KeyEvent {
            code: KeyCode::Escape,
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&esc, &state);

        assert!(screen.history_cursor.is_none());
    }

    #[test]
    fn history_up_recalls_entry() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::QueryBar;
        screen.query_input.set_focused(true);
        screen.query_history = vec![
            QueryHistoryEntry {
                query_text: "first".to_string(),
                ..Default::default()
            },
            QueryHistoryEntry {
                query_text: "second".to_string(),
                ..Default::default()
            },
        ];

        let up = Event::Key(ftui::KeyEvent {
            code: KeyCode::Up,
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&up, &state);

        assert_eq!(screen.history_cursor, Some(0));
        assert_eq!(screen.query_input.value(), "first");
    }

    #[test]
    fn history_down_clears_at_bottom() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::QueryBar;
        screen.query_input.set_focused(true);
        screen.history_cursor = Some(0);
        screen.query_history = vec![QueryHistoryEntry {
            query_text: "old query".to_string(),
            ..Default::default()
        }];
        screen.query_input.set_value("old query");

        let down = Event::Key(ftui::KeyEvent {
            code: KeyCode::Down,
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&down, &state);

        assert!(screen.history_cursor.is_none());
        assert_eq!(screen.query_input.value(), "");
    }

    #[test]
    fn question_mark_opens_query_help_when_query_bar_focused() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::QueryBar;
        screen.query_input.set_focused(true);
        screen.query_input.set_value("deploy");

        let question = Event::Key(ftui::KeyEvent {
            code: KeyCode::Char('?'),
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&question, &state);

        assert!(screen.query_help_visible);
        assert_eq!(screen.query_input.value(), "deploy");
    }

    #[test]
    fn question_mark_does_not_open_query_help_outside_query_bar() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::ResultList;

        let question = Event::Key(ftui::KeyEvent {
            code: KeyCode::Char('?'),
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&question, &state);

        assert!(!screen.query_help_visible);
    }

    #[test]
    fn query_help_popup_dismisses_on_any_key() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::QueryBar;
        screen.query_input.set_focused(true);
        screen.query_input.set_value("deploy");
        screen.query_help_visible = true;

        let key = Event::Key(ftui::KeyEvent {
            code: KeyCode::Char('x'),
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&key, &state);

        assert!(!screen.query_help_visible);
        assert_eq!(screen.query_input.value(), "deploy");
    }

    #[test]
    fn query_help_popup_escape_only_dismisses_popup() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::QueryBar;
        screen.query_input.set_focused(true);
        screen.query_help_visible = true;

        let esc = Event::Key(ftui::KeyEvent {
            code: KeyCode::Escape,
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&esc, &state);

        assert!(!screen.query_help_visible);
        assert_eq!(screen.focus, Focus::QueryBar);
    }

    #[test]
    fn query_bar_shows_the_typed_text_at_every_height() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::QueryBar;
        screen.query_input.set_focused(true);
        screen.query_input.set_value("deploy alpha");

        // Height of the screen area, rows of the bar without its frame.
        for (height, rows) in [(5, 1), (6, 2), (14, 2), (16, 3), (20, 4), (50, 4)] {
            let mut pool = ftui::GraphemePool::new();
            let mut frame = ftui::Frame::new(100, height, &mut pool);
            screen.view(&mut frame, Rect::new(0, 0, 100, height), &state);
            let text = buffer_to_text(&frame.buffer);
            let bar: Vec<&str> = text.lines().skip(1).take(rows).collect();

            assert!(bar[0].contains("deploy alpha"), "height {height}:\n{text}");
            if rows >= 2 {
                assert!(bar[1].contains("Syntax:"), "height {height}:\n{text}");
                assert!(
                    !bar[1].contains("field:value"),
                    "a field prefix is not supported: {text}"
                );
            }
            if rows >= 3 {
                assert!(
                    bar[2].contains("scope:Global  type:Messages"),
                    "height {height}:\n{text}"
                );
            }
            if rows >= 4 {
                assert!(
                    bar[3].contains("req:") && bar[3].contains("avg:"),
                    "height {height}:\n{text}"
                );
            }
        }
    }

    #[test]
    fn query_help_popup_renders_when_visible() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::QueryBar;
        screen.query_input.set_focused(true);
        screen.query_help_visible = true;

        // Tall frame so the help popup has enough inner rows (after
        // Block::bordered() padding) to display all syntax examples.
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 50, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 50), &state);
        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Query Syntax Help"),
            "expected popup title, got:\n{text}"
        );
        // Field scoping is the Field facet, not a subject: prefix (which
        // the default Newest sort never honoured).
        assert!(
            text.contains("Subject or body only: Field facet (f)"),
            "expected field-scope hint, got:\n{text}"
        );
        assert!(!text.contains("subject:deploy"), "{text}");

        // Nothing of the panes below shows through the popup's margin.
        let popup =
            query_help_popup_rect(screen.last_screen_area.get(), screen.last_query_area.get())
                .expect("popup rect");
        let (left, right) = (popup.x + 1, popup.x + popup.width - 2);
        let (top, bottom) = (popup.y + 1, popup.y + popup.height - 2);
        for y in top..=bottom {
            for x in left..=right {
                if y == top || y == bottom || x == left || x == right {
                    let shown = frame.buffer.get(x, y).and_then(|c| c.content.as_char());
                    assert_eq!(shown, Some(' '), "({x},{y}):\n{text}");
                }
            }
        }
    }

    #[test]
    fn query_help_popup_rect_flips_above_query_when_needed() {
        let area = Rect::new(0, 0, 80, 12);
        let query_area = Rect::new(0, 8, 80, 4);
        let popup = query_help_popup_rect(area, query_area).expect("popup rect");
        assert!(popup.y < query_area.y);
    }

    #[test]
    fn query_help_popup_mouse_outside_dismisses_and_traps() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = SearchCockpitScreen::new();
        screen.query_help_visible = true;
        screen.last_screen_area.set(Rect::new(0, 0, 100, 30));
        screen.last_query_area.set(Rect::new(0, 0, 100, 6));

        let click = Event::Mouse(ftui::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            x: 0,
            y: 29,
            modifiers: Modifiers::empty(),
        });
        let _ = screen.update(&click, &state);
        assert!(!screen.query_help_visible);
    }

    #[test]
    fn query_help_popup_mouse_inside_keeps_popup_visible() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = SearchCockpitScreen::new();
        screen.query_help_visible = true;
        screen.last_screen_area.set(Rect::new(0, 0, 100, 30));
        screen.last_query_area.set(Rect::new(0, 0, 100, 6));
        let popup =
            query_help_popup_rect(screen.last_screen_area.get(), screen.last_query_area.get())
                .expect("popup rect");

        let click = Event::Mouse(ftui::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            x: popup.x.saturating_add(1),
            y: popup.y.saturating_add(1),
            modifiers: Modifiers::empty(),
        });
        let _ = screen.update(&click, &state);
        assert!(screen.query_help_visible);
    }

    #[test]
    fn screen_defaults_include_scope() {
        let screen = SearchCockpitScreen::new();
        assert_eq!(screen.scope_mode, ScopeMode::Global);
        assert!(screen.saved_recipes.is_empty());
        assert!(screen.query_history.is_empty());
        assert!(screen.history_cursor.is_none());
        assert!(!screen.recipes_loaded);
    }

    #[test]
    fn ensure_recipes_loaded_preserves_stale_data_and_retries_after_failure() {
        // Regression: `ensure_recipes_loaded` must (a) preserve stale
        // in-memory recipe/history state when the metadata DB cannot be
        // reached, (b) not latch `recipes_loaded=true` on such a failure,
        // and (c) re-read successfully once the backing file becomes
        // usable. Previously this was exercised by pointing at an open DB
        // with missing tables; the underlying `list_recipes` helper now
        // auto-creates its schema on first read, so we instead simulate
        // the "can't even open the file" failure mode and then fix it.
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("search-metadata-retry.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        let mut screen = SearchCockpitScreen::new();
        // No DB file on disk, no prior connection — `open_live_metadata_operation_db_connection`
        // will short-circuit to `Err("Search metadata database unavailable")`.
        screen.metadata_database_url = db_url.clone();
        assert!(!db_path.exists(), "test precondition: DB file is absent");
        screen.saved_recipes = vec![SearchRecipe {
            id: Some(7),
            name: "stale recipe".to_string(),
            ..Default::default()
        }];
        screen.query_history = vec![QueryHistoryEntry {
            query_text: "stale query".to_string(),
            executed_ts: now_micros(),
            ..Default::default()
        }];

        screen.ensure_recipes_loaded();

        assert!(
            !screen.recipes_loaded,
            "failed metadata reads must not latch recipes_loaded=true"
        );
        assert_eq!(
            screen.saved_recipes.len(),
            1,
            "stale recipe should survive a failed open"
        );
        assert_eq!(
            screen.saved_recipes[0].name, "stale recipe",
            "failed load must preserve stale saved recipe state"
        );
        assert_eq!(
            screen.query_history.len(),
            1,
            "stale history should survive a failed open"
        );
        assert_eq!(
            screen.query_history[0].query_text, "stale query",
            "failed load must preserve stale query history"
        );

        // Bring the metadata DB up: create an empty file, open it, and
        // seed it with fresh rows. `list_recipes` / `list_recent_history`
        // self-heal the schema on first read, so we don't need to create
        // tables explicitly — just insert via the public helpers.
        std::fs::write(&db_path, b"").expect("create sqlite placeholder");
        let seed_conn = crate::open_live_metadata_sync_db_connection(&db_url)
            .expect("open seed conn after creating file");
        let recipe_id = insert_recipe(
            &seed_conn,
            &SearchRecipe {
                name: "fresh recipe".to_string(),
                query_text: "fresh".to_string(),
                updated_ts: now_micros(),
                created_ts: now_micros(),
                ..Default::default()
            },
        )
        .expect("insert recipe");
        insert_history(
            &seed_conn,
            &QueryHistoryEntry {
                query_text: "fresh query".to_string(),
                executed_ts: now_micros(),
                ..Default::default()
            },
        )
        .expect("insert history");
        drop(seed_conn);

        screen.ensure_recipes_loaded();

        assert!(
            screen.recipes_loaded,
            "successful retry should latch loaded state"
        );
        assert!(
            screen
                .saved_recipes
                .iter()
                .any(|recipe| recipe.id == Some(recipe_id) && recipe.name == "fresh recipe"),
            "successful retry should replace stale recipes with DB-backed recipes"
        );
        assert!(
            screen
                .query_history
                .iter()
                .any(|entry| entry.query_text == "fresh query"),
            "successful retry should replace stale history with DB-backed history"
        );
    }

    #[test]
    fn extract_snippet_centers_on_match_and_adds_ellipses() {
        let text = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu needle nu xi omicron pi rho sigma tau upsilon phi chi psi omega";
        let terms = vec![QueryTerm {
            text: "needle".to_string(),
            kind: QueryTermKind::Word,
            negated: false,
        }];
        let needles: Vec<String> = terms.iter().map(|term| term.text.clone()).collect();
        let snippet = extract_snippet(text, needles.as_slice(), 40);
        assert!(snippet.contains("needle"));
        assert!(snippet.starts_with('\u{2026}'));
        assert!(snippet.ends_with('\u{2026}'));
    }

    #[test]
    fn extract_context_snippet_includes_line_numbers_and_hit_context() {
        let lines = vec![
            SearchableLine {
                line_no: 3,
                text: "alpha context".to_string(),
            },
            SearchableLine {
                line_no: 4,
                text: "target needle match".to_string(),
            },
            SearchableLine {
                line_no: 5,
                text: "omega context".to_string(),
            },
        ];
        let terms = vec![QueryTerm {
            text: "needle".to_string(),
            kind: QueryTermKind::Word,
            negated: false,
        }];
        let needles: Vec<String> = terms.iter().map(|term| term.text.clone()).collect();

        let snippet = extract_context_snippet_from_lines(&lines, needles.as_slice(), 200);
        assert!(snippet.contains("L4:"));
        assert!(snippet.contains("needle"));
        assert!(snippet.contains(" ⟫ "));
    }

    #[test]
    fn extract_context_snippet_prefers_strongest_hit_line() {
        let lines = vec![
            SearchableLine {
                line_no: 10,
                text: "alpha appears once".to_string(),
            },
            SearchableLine {
                line_no: 11,
                text: "noise section".to_string(),
            },
            SearchableLine {
                line_no: 12,
                text: "alpha and beta both appear here".to_string(),
            },
        ];
        let terms = vec![
            QueryTerm {
                text: "alpha".to_string(),
                kind: QueryTermKind::Word,
                negated: false,
            },
            QueryTerm {
                text: "beta".to_string(),
                kind: QueryTermKind::Word,
                negated: false,
            },
        ];
        let needles: Vec<String> = terms.iter().map(|term| term.text.clone()).collect();

        let snippet = extract_context_snippet_from_lines(&lines, needles.as_slice(), 200);
        assert!(
            snippet.contains("L12:"),
            "snippet should center strongest hit: {snippet}"
        );
        assert!(
            snippet.contains("beta"),
            "snippet should include strongest-hit terms: {snippet}"
        );
    }

    #[test]
    fn markdown_to_searchable_lines_respects_scan_caps() {
        use std::fmt::Write as _;

        let mut markdown = String::new();
        for idx in 0..200 {
            let _ = writeln!(markdown, "line {idx}");
        }
        let lines = markdown_to_searchable_lines(&markdown);
        assert!(lines.len() <= SEARCHABLE_BODY_MAX_LINES);
        assert!(lines.first().is_some_and(|line| line.line_no > 0));
    }

    #[test]
    fn highlight_spans_preserves_text_and_styles_matches() {
        let terms = vec![QueryTerm {
            text: "needle".to_string(),
            kind: QueryTermKind::Word,
            negated: false,
        }];
        let base = Style::default().fg(FACET_LABEL_FG());
        let highlight = Style::default().fg(RESULT_CURSOR_FG()).bold();
        let spans = highlight_spans("xxNEEDLEyy", &terms, Some(base), highlight);

        let plain: String = spans.iter().map(Span::as_str).collect();
        assert_eq!(plain, "xxNEEDLEyy");
        assert!(
            spans
                .iter()
                .any(|s| s.as_str() == "NEEDLE" && s.style == Some(highlight))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.as_str() == "xx" && s.style == Some(base))
        );
    }

    // ──────────────────────────────────────────────────────────────────
    // br-3vwi.4.3: Markdown preview + contextual actions + deep-links
    // ──────────────────────────────────────────────────────────────────

    fn make_msg_entry() -> ResultEntry {
        let full_body = "# Hello\n\nThis is **bold** markdown.".to_string();
        let rendered_body =
            crate::tui_markdown::render_body(&full_body, &crate::tui_theme::markdown_theme());
        ResultEntry {
            id: 42,
            doc_kind: DocKind::Message,
            title: "Test subject".to_string(),
            body_preview: "short preview".to_string(),
            context_snippet: "short preview".to_string(),
            match_count: 1,
            full_body: Some(full_body),
            rendered_body: Some(rendered_body),
            score: Some(0.95),
            importance: Some("normal".to_string()),
            ack_required: Some(false),
            created_ts: Some(1_700_000_000_000_000),
            thread_id: Some("test-thread".to_string()),
            from_agent: Some("GoldFox".to_string()),
            project_id: Some(1),
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
        }
    }

    fn make_agent_entry() -> ResultEntry {
        ResultEntry {
            id: 10,
            doc_kind: DocKind::Agent,
            title: "GoldFox".to_string(),
            body_preview: "agent task description".to_string(),
            context_snippet: String::new(),
            match_count: 0,
            full_body: None,
            rendered_body: None,
            score: None,
            importance: None,
            ack_required: None,
            created_ts: None,
            thread_id: None,
            from_agent: None,
            project_id: Some(1),
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
        }
    }

    fn make_render_cache_entry(id: i64, body_bytes: usize, tail: &str) -> ResultEntry {
        let mut body = String::new();
        while body.len() < body_bytes {
            body.push_str("ordinary synthetic observation preserves every original message byte\n");
        }
        body.push_str(tail);
        let mut entry = make_msg_entry();
        entry.id = id;
        entry.full_body = Some(body);
        entry.rendered_body = None;
        entry
    }

    fn assert_render_cache_within_budget(screen: &SearchCockpitScreen) {
        let cache = screen.rendered_cache.borrow();
        assert!(cache.retained_bytes <= RENDER_CACHE_MAX_BYTES);
        assert!(cache.entries.len() <= RENDER_CACHE_MAX_ENTRIES);
        // This lower bound is deliberately independent of the production
        // accounting helper. Both layers own their cloned String storage.
        let owned_string_bytes: usize = cache
            .entries
            .iter()
            .flat_map(|entry| entry.rendered.lines())
            .flat_map(Line::spans)
            .map(|span| {
                let content = match &span.content {
                    Cow::Owned(value) => value.capacity(),
                    Cow::Borrowed(_) => 0,
                };
                content
                    + match &span.link {
                        Some(Cow::Owned(value)) => value.capacity(),
                        Some(Cow::Borrowed(_)) | None => 0,
                    }
            })
            .sum();
        assert!(
            cache.retained_bytes >= owned_string_bytes,
            "the shared charge must cover all owned body and hyperlink strings"
        );
        assert!(owned_string_bytes <= RENDER_CACHE_MAX_BYTES);
    }

    fn assert_detail_renders_full_body_tail(
        entry: &ResultEntry,
        rendered: &Arc<Text<'static>>,
        tail: &str,
    ) {
        assert!(
            rendered
                .to_plain_text()
                .ends_with(entry.full_body.as_deref().unwrap()),
            "the detail renderer must retain the complete original body"
        );
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 32, &mut pool);
        let max_scroll = Cell::new(0);
        render_detail(
            &mut frame,
            Rect::new(0, 0, 120, 32),
            Some(entry),
            &Cell::new(usize::MAX),
            &[],
            None,
            None,
            Some((rendered, &RefCell::new(None))),
            true,
            DetailViewMode::Markdown,
            None,
            0,
            &max_scroll,
        );
        assert!(max_scroll.get() > 0, "the fixture must exercise scrolling");
        assert!(
            max_scroll.get() < usize::from(u16::MAX),
            "the fixture must fit the renderer's existing scroll range"
        );
        assert!(
            buffer_to_text(&frame.buffer).contains(tail),
            "the complete body tail must remain visible after scrolling"
        );
    }

    #[test]
    fn cached_rendered_markdown_counts_only_cache_misses() {
        let _theme =
            ftui_extras::theme::ScopedThemeLock::new(ftui_extras::theme::ThemeId::CyberpunkAurora);
        let screen = SearchCockpitScreen::new();
        let entry = make_msg_entry();
        assert_eq!(screen.preview_markdown_render_count.get(), 0);

        let first = screen
            .cached_rendered_markdown(&entry)
            .expect("first body render");
        assert_eq!(screen.preview_markdown_render_count.get(), 1);

        let repeated = screen
            .cached_rendered_markdown(&entry)
            .expect("cached body render");
        assert!(Arc::ptr_eq(&first, &repeated));
        let detail = screen.cached_rendered_detail(&entry);
        let repeated_detail = screen.cached_rendered_detail(&entry);
        assert!(Arc::ptr_eq(&detail, &repeated_detail));
        assert_eq!(screen.preview_markdown_render_count.get(), 1);
        assert_eq!(screen.rendered_cache.borrow().entries.len(), 2);
        assert_render_cache_within_budget(&screen);
    }

    #[test]
    fn render_cache_bounds_large_bodies_across_both_layers_and_rebuilds_evictions() {
        let _theme =
            ftui_extras::theme::ScopedThemeLock::new(ftui_extras::theme::ThemeId::CyberpunkAurora);
        let screen = SearchCockpitScreen::new();
        let first = make_render_cache_entry(1_000, 128 * 1024, "FINAL BODY CANARY FIRST");
        let body = screen
            .cached_rendered_markdown(&first)
            .expect("render first body");
        let detail = screen.cached_rendered_detail(&first);
        let first_body = Arc::downgrade(&body);
        let first_detail = Arc::downgrade(&detail);
        assert_eq!(body.to_plain_text(), first.full_body.as_deref().unwrap());
        assert_detail_renders_full_body_tail(&first, &detail, "FINAL BODY CANARY FIRST");
        drop(body);
        drop(detail);
        let mut visited_body_bytes = first.full_body.as_ref().unwrap().len() * 2;
        let mut visited_render_entries = 2;
        for id in 1_001..1_032 {
            let tail = format!("FINAL BODY CANARY {id}");
            let entry = make_render_cache_entry(id, 128 * 1024, &tail);
            let body = screen
                .cached_rendered_markdown(&entry)
                .expect("render full body");
            let detail = screen.cached_rendered_detail(&entry);
            assert_eq!(body.to_plain_text(), entry.full_body.as_deref().unwrap());
            assert!(
                detail
                    .to_plain_text()
                    .ends_with(entry.full_body.as_deref().unwrap())
            );
            visited_body_bytes += entry.full_body.as_ref().unwrap().len() * 2;
            visited_render_entries += 2;
            assert_render_cache_within_budget(&screen);
            let cache = screen.rendered_cache.borrow();
            assert!(
                cache.entries.iter().any(|entry| {
                    matches!(entry.key, RenderedTextCacheKey::Markdown(entry_id, _) if entry_id == id)
                }),
                "each individual body must fit admission; this is an aggregate-budget test"
            );
            assert!(cache.entries.iter().any(|entry| {
                matches!(entry.key, RenderedTextCacheKey::Detail((entry_id, _, _, _)) if entry_id == id)
            }));
        }
        assert!(visited_body_bytes > RENDER_CACHE_MAX_BYTES);
        assert!(visited_render_entries < RENDER_CACHE_MAX_ENTRIES);
        assert!(
            first_body.upgrade().is_none() && first_detail.upgrade().is_none(),
            "byte pressure must release both old render allocations before the entry limit"
        );
        let renders_before = screen.preview_markdown_render_count.get();
        let rebuilt = screen.cached_rendered_detail(&first);
        assert_eq!(
            screen.preview_markdown_render_count.get(),
            renders_before + 1
        );
        assert_detail_renders_full_body_tail(&first, &rebuilt, "FINAL BODY CANARY FIRST");
        let repeated = screen.cached_rendered_detail(&first);
        assert!(Arc::ptr_eq(&rebuilt, &repeated));
        assert_eq!(
            screen.preview_markdown_render_count.get(),
            renders_before + 1
        );
        assert_render_cache_within_budget(&screen);
    }

    #[test]
    fn render_cache_bypasses_oversized_bodies_without_truncating_detail_frames() {
        let _theme =
            ftui_extras::theme::ScopedThemeLock::new(ftui_extras::theme::ThemeId::CyberpunkAurora);
        let mut screen = SearchCockpitScreen::new();
        let small = make_msg_entry();
        let small_body = screen
            .cached_rendered_markdown(&small)
            .expect("warm small body");
        let small_detail = screen.cached_rendered_detail(&small);
        let retained_before = screen.rendered_cache.borrow().retained_bytes;
        let entry = make_render_cache_entry(
            9_000,
            RENDER_CACHE_MAX_ENTRY_BYTES + 1_024,
            "FINAL OVERSIZED BODY CANARY",
        );
        let body = screen
            .cached_rendered_markdown(&entry)
            .expect("oversized full body");
        assert_eq!(body.to_plain_text(), entry.full_body.as_deref().unwrap());
        let body_witness = Arc::downgrade(&body);
        drop(body);
        assert!(
            body_witness.upgrade().is_none(),
            "oversized bodies must not be retained"
        );
        let detail = screen.cached_rendered_detail(&entry);
        assert_detail_renders_full_body_tail(&entry, &detail, "FINAL OVERSIZED BODY CANARY");
        let detail_witness = Arc::downgrade(&detail);
        drop(detail);
        assert!(
            detail_witness.upgrade().is_none(),
            "oversized details must not be retained"
        );

        // Exercise the actual screen view: a bypass must parse once per frame,
        // even though the composed detail also requests its markdown body.
        screen.results = vec![entry];
        screen.rebuild_result_rows();
        screen.dock.visible = true;
        screen.dock.position = DockPosition::Bottom;
        screen.dock.set_ratio(0.7);
        screen.detail_scroll.set(usize::MAX);
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        for _ in 0..2 {
            let renders_before = screen.preview_markdown_render_count.get();
            let mut frame = ftui::Frame::new(160, 50, &mut pool);
            screen.view(&mut frame, Rect::new(0, 0, 160, 50), &state);
            assert_eq!(
                screen.preview_markdown_render_count.get(),
                renders_before + 1
            );
            assert!(screen.last_detail_max_scroll.get() > 0);
            assert!(screen.last_detail_max_scroll.get() < usize::from(u16::MAX));
            assert!(
                buffer_to_text(&frame.buffer).contains("FINAL OVERSIZED BODY CANARY"),
                "oversized full-body tails must remain visible through MailScreen::view"
            );
            assert_render_cache_within_budget(&screen);
            assert_eq!(
                screen.rendered_cache.borrow().retained_bytes,
                retained_before
            );
            assert_eq!(screen.rendered_cache.borrow().entries.len(), 2);
        }
        assert!(Arc::ptr_eq(
            &small_body,
            &screen
                .cached_rendered_markdown(&small)
                .expect("small body survived bypass")
        ));
        assert!(Arc::ptr_eq(
            &small_detail,
            &screen.cached_rendered_detail(&small)
        ));
    }

    #[test]
    fn render_cache_applies_entry_limit_across_both_render_layers() {
        let _theme =
            ftui_extras::theme::ScopedThemeLock::new(ftui_extras::theme::ThemeId::CyberpunkAurora);
        let screen = SearchCockpitScreen::new();
        let first = make_render_cache_entry(20_000, 0, "FIRST SMALL BODY");
        let first_body = screen.cached_rendered_markdown(&first).expect("small body");
        let first_detail = screen.cached_rendered_detail(&first);
        let body_witness = Arc::downgrade(&first_body);
        let detail_witness = Arc::downgrade(&first_detail);
        drop(first_body);
        drop(first_detail);
        for offset in 1..=RENDER_CACHE_MAX_ENTRIES / 2 {
            let entry = make_render_cache_entry(
                20_000 + i64::try_from(offset).unwrap(),
                0,
                "SMALL COMPLETE BODY",
            );
            let _ = screen.cached_rendered_detail(&entry);
            assert_render_cache_within_budget(&screen);
        }
        let cache = screen.rendered_cache.borrow();
        assert_eq!(cache.entries.len(), RENDER_CACHE_MAX_ENTRIES);
        assert!(cache.retained_bytes < RENDER_CACHE_MAX_BYTES / 2);
        assert!(body_witness.upgrade().is_none());
        assert!(detail_witness.upgrade().is_none());
    }

    #[test]
    fn render_cache_releases_old_details_without_reparsing_the_body() {
        let _theme =
            ftui_extras::theme::ScopedThemeLock::new(ftui_extras::theme::ThemeId::CyberpunkAurora);
        let mut screen = SearchCockpitScreen::new();
        let entry = make_render_cache_entry(30_000, 16 * 1024, "FINAL GENERATION BODY CANARY");
        let body = screen
            .cached_rendered_markdown(&entry)
            .expect("stable body");
        let mut old_detail: Option<std::sync::Weak<Text<'static>>> = None;
        for generation in 0..32 {
            if generation == 30 {
                screen.detail_cache_generation = u64::MAX;
            }
            let hint = format!("generation observation {generation}");
            screen.last_diagnostics = Some(SearchDegradedDiagnostics {
                degraded: true,
                fallback_mode: None,
                timeout_stage: None,
                budget_tier: None,
                budget_exhausted: None,
                remediation_hint: Some(hint.clone()),
            });
            screen.refresh_detail_cache_generation();
            if generation >= 30 {
                assert_eq!(screen.detail_cache_generation, u64::MAX);
            }
            if let Some(previous) = old_detail.take() {
                assert!(
                    previous.upgrade().is_none(),
                    "obsolete detail must be released immediately"
                );
            }
            let detail = screen.cached_rendered_detail(&entry);
            let visible = detail.to_plain_text();
            assert!(visible.contains(&hint));
            assert!(visible.ends_with(entry.full_body.as_deref().unwrap()));
            assert_eq!(screen.preview_markdown_render_count.get(), 1);
            assert!(Arc::ptr_eq(
                &body,
                &screen
                    .cached_rendered_markdown(&entry)
                    .expect("body reused across generation")
            ));
            assert_eq!(screen.rendered_cache.borrow().entries.len(), 2);
            assert_render_cache_within_budget(&screen);
            old_detail = Some(Arc::downgrade(&detail));
        }
    }

    #[test]
    fn render_cache_releases_obsolete_themes_and_keeps_full_body_content() {
        use ftui_extras::theme::{ScopedThemeLock, ThemeId};

        let _theme = ScopedThemeLock::new(ThemeId::CyberpunkAurora);
        let screen = SearchCockpitScreen::new();
        let entry = make_render_cache_entry(40_000, 16 * 1024, "FINAL THEME BODY CANARY");
        let mut old_body: Option<std::sync::Weak<Text<'static>>> = None;
        let mut old_detail: Option<std::sync::Weak<Text<'static>>> = None;
        for (index, theme) in [
            ThemeId::CyberpunkAurora,
            ThemeId::Darcula,
            ThemeId::LumenLight,
            ThemeId::NordicFrost,
            ThemeId::CyberpunkAurora,
        ]
        .into_iter()
        .enumerate()
        {
            let _ = crate::tui_theme::set_theme_and_get_name(theme);
            let body = screen
                .cached_rendered_markdown(&entry)
                .expect("body under current theme");
            let detail = screen.cached_rendered_detail(&entry);
            assert_eq!(body.to_plain_text(), entry.full_body.as_deref().unwrap());
            assert!(
                detail
                    .to_plain_text()
                    .ends_with(entry.full_body.as_deref().unwrap())
            );
            assert_eq!(
                screen.preview_markdown_render_count.get(),
                u64::try_from(index).unwrap() + 1
            );
            if let Some(previous) = old_body.take() {
                assert!(previous.upgrade().is_none());
            }
            if let Some(previous) = old_detail.take() {
                assert!(previous.upgrade().is_none());
            }
            assert_eq!(screen.rendered_cache.borrow().entries.len(), 2);
            assert_render_cache_within_budget(&screen);
            old_body = Some(Arc::downgrade(&body));
            old_detail = Some(Arc::downgrade(&detail));
        }
    }

    #[test]
    fn render_cache_accounts_spare_capacity_and_owned_hyperlinks() {
        let mut content = String::with_capacity(4_096);
        content.push_str("owned body");
        let mut link = String::with_capacity(8_192);
        link.push_str("https://example.test/owned");
        let string_capacity = content.capacity() + link.capacity();
        let style = Style::default().bold();
        let mut spans = Vec::with_capacity(128);
        spans.push(Span::styled(content, style).link(link));
        spans.push(Span::raw(" borrowed body").link("https://example.test/borrowed"));
        let span_capacity = spans.capacity();
        let mut lines = Vec::with_capacity(64);
        lines.push(Line::from_spans(spans));
        lines.push(Line::raw("FINAL ACCOUNTING TAIL"));
        let line_capacity = lines.capacity();
        let text = Text::from_lines(lines);
        let expected = text.clone();
        let mut cache = RenderedTextCache::default();
        let rendered = cache.insert(RenderedTextCacheKey::Markdown(50_000, "fixture"), text);
        assert_eq!(rendered.as_ref(), &expected);
        assert!(matches!(
            &rendered.lines()[0].spans()[0].content,
            Cow::Owned(_)
        ));
        assert!(matches!(
            &rendered.lines()[0].spans()[1].content,
            Cow::Borrowed(_)
        ));
        assert_eq!(rendered.lines()[0].spans()[0].style, Some(style));
        assert_eq!(cache.entries.len(), 1);
        let charged = cache.entries[0].retained_bytes;
        assert!(
            charged
                >= string_capacity
                    + span_capacity * size_of::<Span<'static>>()
                    + line_capacity * size_of::<Line<'static>>(),
            "unused line/span/String capacities and owned link storage must all be charged"
        );
        drop(cache);

        // Consume the actual returned allocation after cache ownership ends;
        // do not clone it, because cloning could discard the original slack.
        let text = Arc::try_unwrap(rendered).expect("only caller owns the admitted render");
        let lines: Vec<Line<'static>> = text.into_iter().collect();
        let mut actual = size_of::<Text<'static>>()
            + 2 * size_of::<usize>()
            + lines.capacity() * size_of::<Line<'static>>();
        for line in lines {
            let spans: Vec<Span<'static>> = line.into_iter().collect();
            actual += spans.capacity() * size_of::<Span<'static>>();
            for span in spans {
                if let Cow::Owned(value) = span.content {
                    actual += value.capacity();
                }
                if let Some(Cow::Owned(value)) = span.link {
                    actual += value.capacity();
                }
            }
        }
        assert!(
            charged >= actual,
            "recorded bytes must cover actual retained allocations"
        );
    }

    #[test]
    fn render_cache_oversize_accounting_preserves_unvisited_text() {
        let mut cache = RenderedTextCache::default();
        let warm_key = RenderedTextCacheKey::Markdown(60_000, "fixture");
        let warm = cache.insert(warm_key, Text::raw("ordinary cached observation"));
        let retained_before = cache.retained_bytes;
        for component in ["lines", "spans", "content", "link"] {
            let mut content = String::with_capacity(if component == "content" {
                RENDER_CACHE_MAX_ENTRY_BYTES + 1
            } else {
                32
            });
            content.push_str("first visible span");
            let mut link = String::with_capacity(if component == "link" {
                RENDER_CACHE_MAX_ENTRY_BYTES + 1
            } else {
                64
            });
            link.push_str("https://example.test/retained");
            let mut spans = Vec::with_capacity(if component == "spans" {
                RENDER_CACHE_MAX_ENTRY_BYTES / size_of::<Span<'static>>() + 1
            } else {
                2
            });
            spans.push(Span::styled(content, Style::default().bold()).link(link));
            spans.push(Span::raw(" second visible span"));
            let mut lines = Vec::with_capacity(if component == "lines" {
                RENDER_CACHE_MAX_ENTRY_BYTES / size_of::<Line<'static>>() + 1
            } else {
                3
            });
            lines.push(Line::from_spans(spans));
            lines.push(Line::new());
            lines.push(Line::from_spans([
                Span::styled("UNVISITED FULL TAIL", Style::default().italic())
                    .link("https://example.test/tail"),
                Span::raw(" after accounting stops"),
            ]));
            let text = Text::from_lines(lines);
            let expected = text.clone();
            let rendered = cache.insert(RenderedTextCacheKey::Markdown(60_001, "fixture"), text);
            assert_eq!(
                rendered.as_ref(),
                &expected,
                "oversized {component} must preserve all text"
            );
            assert_eq!(cache.retained_bytes, retained_before);
            assert_eq!(cache.entries.len(), 1);
            assert!(Arc::ptr_eq(
                &warm,
                &cache.get(warm_key).expect("warm entry retained")
            ));
            let witness = Arc::downgrade(&rendered);
            drop(rendered);
            assert!(
                witness.upgrade().is_none(),
                "oversized {component} must bypass admission"
            );
        }
    }

    #[test]
    fn detail_cache_generation_invalidates_detail_render_cache() {
        let _theme =
            ftui_extras::theme::ScopedThemeLock::new(ftui_extras::theme::ThemeId::CyberpunkAurora);
        let mut screen = SearchCockpitScreen::new();
        let entry = make_agent_entry();

        screen.refresh_detail_cache_generation();
        let generation_before = screen.detail_cache_generation;
        assert!(generation_before > 0);

        let _ = screen.cached_rendered_detail(&entry);
        assert_eq!(screen.preview_markdown_render_count.get(), 1);
        let _ = screen.cached_rendered_detail(&entry);
        assert_eq!(screen.preview_markdown_render_count.get(), 1);

        screen.highlight_terms = vec![QueryTerm {
            text: "gold".to_string(),
            kind: QueryTermKind::Word,
            negated: false,
        }];
        screen.refresh_detail_cache_generation();
        assert!(screen.detail_cache_generation > generation_before);

        let _ = screen.cached_rendered_detail(&entry);
        assert_eq!(screen.preview_markdown_render_count.get(), 2);
    }

    #[test]
    fn result_entry_full_body_populated_for_messages() {
        let entry = make_msg_entry();
        assert!(entry.full_body.is_some());
        assert!(entry.full_body.as_ref().unwrap().contains("**bold**"));
    }

    #[test]
    fn result_entry_full_body_none_for_agents() {
        let entry = make_agent_entry();
        assert!(entry.full_body.is_none());
    }

    #[test]
    fn render_detail_with_markdown_no_panic() {
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 30, &mut pool);
        let entry = make_msg_entry();
        render_detail(
            &mut frame,
            Rect::new(0, 0, 80, 30),
            Some(&entry),
            &Cell::new(0),
            &[],
            None,
            None,
            None,
            true,
            DetailViewMode::Markdown,
            None,
            0,
            &Cell::new(0),
        );
        let text = buffer_to_text(&frame.buffer);
        // Should contain the body header
        assert!(
            text.contains("Body"),
            "detail should show Body header, got:\n{text}"
        );
        // Should contain action bar keys
        assert!(
            text.contains("Enter"),
            "detail should show Enter action, got:\n{text}"
        );
        assert!(
            text.contains("Thread"),
            "detail should show Thread action, got:\n{text}"
        );
    }

    #[test]
    fn render_detail_plain_preview_when_no_full_body() {
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 20, &mut pool);
        let entry = make_agent_entry();
        render_detail(
            &mut frame,
            Rect::new(0, 0, 80, 20),
            Some(&entry),
            &Cell::new(0),
            &[],
            None,
            None,
            None,
            true,
            DetailViewMode::Markdown,
            None,
            0,
            &Cell::new(0),
        );
        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Preview"),
            "agent detail should show Preview header, got:\n{text}"
        );
    }

    #[test]
    fn render_detail_no_entry_shows_prompt() {
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(60, 10, &mut pool);
        render_detail(
            &mut frame,
            Rect::new(0, 0, 60, 10),
            None,
            &Cell::new(0),
            &[],
            None,
            None,
            None,
            true,
            DetailViewMode::Markdown,
            None,
            0,
            &Cell::new(0),
        );
        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Select a result"),
            "should show selection prompt, got:\n{text}"
        );
    }

    #[test]
    fn a_wrapped_detail_is_kept_until_the_text_or_the_width_changes() {
        let wrapped = RefCell::new(None);
        let picture = |text: &Arc<Text<'static>>, width: u16, wrapped: &RefCell<_>| {
            let mut pool = ftui::GraphemePool::new();
            let mut frame = ftui::Frame::new(width, 20, &mut pool);
            render_detail(
                &mut frame,
                Rect::new(0, 0, width, 20),
                Some(&make_msg_entry()),
                &Cell::new(0),
                &[],
                None,
                None,
                Some((text, wrapped)),
                true,
                DetailViewMode::Markdown,
                None,
                0,
                &Cell::new(0),
            );
            buffer_to_text(&frame.buffer)
        };
        let kept = || {
            let wrapped = wrapped.borrow();
            wrapped
                .as_ref()
                .map(|detail: &WrappedDetail| detail.lines.as_ptr())
        };
        let first = Arc::new(Text::raw("first ".repeat(40)));
        let second = Arc::new(Text::raw("second ".repeat(40)));
        picture(&first, 60, &wrapped);
        let before = kept();
        picture(&first, 60, &wrapped);
        assert_eq!(kept(), before, "the same text was wrapped again");
        for (text, width) in [(&second, 60), (&second, 40), (&first, 40), (&first, 60)] {
            assert_eq!(
                picture(text, width, &wrapped),
                picture(text, width, &RefCell::new(None)),
                "{width} columns"
            );
        }
    }

    #[test]
    fn every_line_and_every_json_row_of_a_result_can_be_seen() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let picture = |screen: &SearchCockpitScreen, width, height| -> Vec<String> {
            let mut pool = ftui::GraphemePool::new();
            let mut frame = ftui::Frame::new(width, height, &mut pool);
            screen.view(&mut frame, Rect::new(0, 0, width, height), &state);
            let detail = screen.last_detail_area.get();
            buffer_to_text(&frame.buffer)
                .lines()
                .skip(usize::from(detail.y))
                .take(usize::from(detail.height))
                .map(|line| {
                    let row: String = line
                        .chars()
                        .skip(usize::from(detail.x) + 1)
                        .take(usize::from(detail.width).saturating_sub(3))
                        .filter(|c| !c.is_whitespace())
                        .collect();
                    // The scroll bar ends every row.
                    row.trim_end_matches(['│', '█']).to_string()
                })
                .collect()
        };
        for (width, height) in [(80, 22), (120, 38), (160, 48)] {
            let mut screen = SearchCockpitScreen::new();
            screen.search_dirty = false;
            screen.focus = Focus::ResultList;
            let mut entry = make_msg_entry();
            entry.title = format!("{}TITLE-END", "a long title ".repeat(8));
            entry.full_body = Some(format!(
                "{}see /data/projects/{}PATH-END and\n\nLAST",
                "word ".repeat(300),
                "folder/".repeat(20)
            ));
            entry.rendered_body = None;
            screen.results = vec![entry.clone()];
            screen.rebuild_result_rows();
            let mut seen = picture(&screen, width, height).concat();
            for _ in 0..200 {
                screen.scroll_detail_by(1);
                seen.push_str(&picture(&screen, width, height).concat());
            }
            for expected in ["TITLE-END", "LAST"] {
                assert!(seen.contains(expected), "{width}x{height}: {expected}");
            }
            assert_eq!(
                screen.detail_scroll.get(),
                screen.last_detail_max_scroll.get()
            );
            let end = picture(&screen, width, height).concat();
            assert!(end.contains("PATH-END"), "{width}x{height}: {end}");

            entry.id += 1;
            entry.full_body = Some(format!(
                "{{{}}}",
                (0..40)
                    .map(|n| format!("\"key{n:02}\":{n}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ));
            screen.results = vec![entry];
            screen.rebuild_result_rows();
            screen.toggle_detail_view_mode();
            assert_eq!(screen.detail_view_mode.get(), DetailViewMode::JsonTree);
            for key in std::iter::repeat_n('j', 42).chain(std::iter::repeat_n('k', 42)) {
                let _ = screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char(key))), &state);
                let rows = picture(&screen, width, height);
                let tree = screen.json_tree_state.borrow();
                let selected: String = tree.rows()[tree.cursor()]
                    .line
                    .to_plain_text()
                    .split_whitespace()
                    .collect();
                // On a narrow panel the first row of the tree takes two lines.
                let drawn = rows.concat();
                let marked: Vec<_> = drawn.split('▸').skip(1).collect();
                assert!(
                    matches!(marked[..], [row] if row.starts_with(&selected)),
                    "{width}x{height}, {selected}: {rows:#?}"
                );
            }
        }
    }

    #[test]
    fn detail_json_tree_toggle_and_expand_collapse() {
        let mut screen = SearchCockpitScreen::new();
        screen.last_detail_area.set(Rect::new(0, 0, 80, 12));
        let mut entry = make_msg_entry();
        entry.full_body = Some(r#"{"a":{"b":1},"list":[1,2]}"#.to_string());
        entry.rendered_body = None;
        screen.results = vec![entry];
        screen.focus = Focus::ResultList;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('J'))), &state);
        assert_eq!(screen.detail_view_mode.get(), DetailViewMode::JsonTree);
        assert!(screen.json_tree_state.borrow().is_available());
        assert!(screen.json_tree_state.borrow().rows().len() > 1);

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Enter)), &state);
        assert_eq!(screen.json_tree_state.borrow().rows().len(), 1);

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Enter)), &state);
        assert!(screen.json_tree_state.borrow().rows().len() > 1);

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('J'))), &state);
        assert_eq!(screen.detail_view_mode.get(), DetailViewMode::Markdown);
    }

    #[test]
    fn copyable_content_returns_json_node_payload_in_tree_mode() {
        let mut screen = SearchCockpitScreen::new();
        screen.last_detail_area.set(Rect::new(0, 0, 80, 12));
        let mut entry = make_msg_entry();
        entry.full_body = Some(r#"{"outer":{"inner":42}}"#.to_string());
        entry.rendered_body = None;
        screen.results = vec![entry];
        screen.focus = Focus::ResultList;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('J'))), &state);
        let payload = screen.copyable_content().expect("copy payload");
        assert!(
            payload.contains("path: $"),
            "payload should include JSON path"
        );
        assert!(payload.contains("value:"), "payload should include value");

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('j'))), &state);
        let child_payload = screen.copyable_content().expect("child payload");
        assert!(
            child_payload.contains("path: $/outer"),
            "child payload should include selected node path"
        );
    }

    #[test]
    fn save_and_apply_named_preset_roundtrip() {
        let mut screen = SearchCockpitScreen::new();
        let temp = tempfile::tempdir().expect("tempdir");
        screen.filter_presets_path = temp.path().join("search-presets.json");

        screen.query_input.set_value("urgent triage");
        screen.scope_mode = ScopeMode::Project;
        screen.doc_kind_filter = DocKindFilter::Projects;
        screen.importance_filter = ImportanceFilter::Urgent;
        screen.ack_filter = AckFilter::Required;
        screen.sort_direction = SortDirection::Relevance;
        screen.field_scope = FieldScope::BodyOnly;
        screen.search_mode = SearchModeFilter::Hybrid;
        screen.explain_toggle = ExplainToggle::On;
        screen.thread_filter = Some("br-2bbt".to_string());

        assert!(screen.save_named_preset("triage", Some("search triage defaults".to_string())));
        assert_eq!(screen.preset_names(), vec!["triage".to_string()]);

        screen.query_input.clear();
        screen.scope_mode = ScopeMode::Global;
        screen.doc_kind_filter = DocKindFilter::Messages;
        screen.importance_filter = ImportanceFilter::Any;
        screen.ack_filter = AckFilter::Any;
        screen.sort_direction = SortDirection::NewestFirst;
        screen.field_scope = FieldScope::SubjectAndBody;
        screen.search_mode = SearchModeFilter::Auto;
        screen.explain_toggle = ExplainToggle::Off;
        screen.thread_filter = None;

        assert!(screen.apply_named_preset("triage"));
        assert_eq!(screen.query_input.value(), "urgent triage");
        assert_eq!(screen.scope_mode, ScopeMode::Project);
        assert_eq!(screen.doc_kind_filter, DocKindFilter::Projects);
        assert_eq!(screen.importance_filter, ImportanceFilter::Urgent);
        assert_eq!(screen.ack_filter, AckFilter::Required);
        assert_eq!(screen.sort_direction, SortDirection::Relevance);
        assert_eq!(screen.field_scope, FieldScope::BodyOnly);
        assert_eq!(screen.search_mode, SearchModeFilter::Hybrid);
        assert_eq!(screen.explain_toggle, ExplainToggle::On);
        assert_eq!(screen.thread_filter.as_deref(), Some("br-2bbt"));
        assert!(screen.search_dirty);
    }

    #[test]
    fn action_bar_shows_thread_for_message() {
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 2, &mut pool);
        let entry = make_msg_entry();
        render_action_bar(&mut frame, Rect::new(0, 0, 80, 1), &entry);
        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Thread"),
            "message action bar should show Thread, got:\n{text}"
        );
        assert!(
            text.contains("Agent"),
            "message action bar should show Agent, got:\n{text}"
        );
        assert!(
            text.contains("Timeline"),
            "message action bar should show Timeline, got:\n{text}"
        );
    }

    #[test]
    fn action_bar_hides_thread_for_agent() {
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 2, &mut pool);
        let entry = make_agent_entry();
        render_action_bar(&mut frame, Rect::new(0, 0, 80, 1), &entry);
        let text = buffer_to_text(&frame.buffer);
        assert!(
            !text.contains("Thread"),
            "agent action bar should not show Thread, got:\n{text}"
        );
        assert!(
            !text.contains("Agent"),
            "agent action bar should not show Agent, got:\n{text}"
        );
    }

    #[test]
    fn o_key_emits_thread_deep_link() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::ResultList;
        screen.results = vec![make_msg_entry()];
        screen.cursor = 0;

        let o = Event::Key(ftui::KeyEvent {
            code: KeyCode::Char('o'),
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let cmd = screen.update(&o, &state);

        // Should emit a DeepLink command (non-None)
        assert!(
            !matches!(cmd, Cmd::None),
            "o key should emit deep link for thread"
        );
    }

    #[test]
    fn a_key_emits_agent_deep_link() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::ResultList;
        screen.results = vec![make_msg_entry()];
        screen.cursor = 0;

        let a = Event::Key(ftui::KeyEvent {
            code: KeyCode::Char('a'),
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let cmd = screen.update(&a, &state);

        assert!(
            !matches!(cmd, Cmd::None),
            "a key should emit deep link for agent"
        );
    }

    #[test]
    fn shift_t_key_emits_timeline_deep_link() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::ResultList;
        screen.results = vec![make_msg_entry()];
        screen.cursor = 0;

        let t = Event::Key(ftui::KeyEvent {
            code: KeyCode::Char('T'),
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let cmd = screen.update(&t, &state);

        assert!(
            !matches!(cmd, Cmd::None),
            "T key should emit deep link for timeline"
        );
    }

    #[test]
    fn o_key_noop_when_no_thread_id() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::ResultList;
        screen.results = vec![make_agent_entry()];
        screen.cursor = 0;

        let o = Event::Key(ftui::KeyEvent {
            code: KeyCode::Char('o'),
            kind: KeyEventKind::Press,
            modifiers: Modifiers::empty(),
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let cmd = screen.update(&o, &state);

        assert!(
            matches!(cmd, Cmd::None),
            "o key should be noop for agent (no thread_id)"
        );
    }

    #[test]
    fn keybindings_include_contextual_actions() {
        let screen = SearchCockpitScreen::new();
        let bindings = screen.keybindings();
        let actions: Vec<&str> = bindings.iter().map(|h| h.action).collect();
        assert!(
            actions.contains(&"Open thread"),
            "keybindings should include 'Open thread'"
        );
        assert!(
            actions.contains(&"Jump to agent"),
            "keybindings should include 'Jump to agent'"
        );
        assert!(
            actions.contains(&"Timeline at time"),
            "keybindings should include 'Timeline at time'"
        );
    }

    // ── truncate_str UTF-8 safety ────────────────────────────────────

    #[test]
    fn truncate_str_ascii_unchanged() {
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn truncate_str_ascii_exact_boundary() {
        assert_eq!(truncate_str("hello", 5), "hello");
    }

    #[test]
    fn truncate_str_ascii_truncated() {
        let r = truncate_str("hello world", 6);
        assert_eq!(r.chars().count(), 6);
        assert!(r.ends_with('\u{2026}'));
    }

    #[test]
    fn truncate_str_zero_returns_empty() {
        assert_eq!(truncate_str("hello", 0), "");
    }

    #[test]
    fn truncate_str_3byte_arrow_no_panic() {
        let s = "foo → bar → baz → qux";
        let r = truncate_str(s, 8);
        assert_eq!(r.chars().count(), 8);
        assert!(r.ends_with('\u{2026}'));
    }

    #[test]
    fn truncate_str_cjk_no_panic() {
        let s = "日本語テスト文字列";
        let r = truncate_str(s, 5);
        assert_eq!(r.chars().count(), 5);
        assert!(r.starts_with("日本語テ"));
    }

    #[test]
    fn truncate_str_emoji_no_panic() {
        let s = "🔥🚀💡🎯🏆😊";
        let r = truncate_str(s, 4);
        assert_eq!(r.chars().count(), 4);
        assert!(r.starts_with("🔥🚀💡"));
    }

    #[test]
    fn truncate_str_mixed_multibyte() {
        let s = "hello→world🔥test";
        for max in 1..=s.chars().count() {
            let r = truncate_str(s, max);
            assert!(
                r.chars().count() <= max,
                "max={max} got {}",
                r.chars().count()
            );
        }
    }

    #[test]
    fn truncate_str_empty_input() {
        assert_eq!(truncate_str("", 5), "");
    }

    #[test]
    fn query_lab_hidden_by_default() {
        let screen = SearchCockpitScreen::new();
        assert!(
            !screen.query_lab_visible,
            "query lab should be hidden by default"
        );
    }

    #[test]
    fn l_key_toggles_query_lab() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::ResultList;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        // Press L to show query lab
        let l_key = Event::Key(ftui::KeyEvent::new(KeyCode::Char('L')));
        screen.update(&l_key, &state);
        assert!(screen.query_lab_visible, "L should toggle query lab on");

        // Press L again to hide
        screen.update(&l_key, &state);
        assert!(!screen.query_lab_visible, "L should toggle query lab off");
    }

    #[test]
    fn l_key_works_in_facet_rail() {
        let mut screen = SearchCockpitScreen::new();
        screen.focus = Focus::FacetRail;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let l_key = Event::Key(ftui::KeyEvent::new(KeyCode::Char('L')));
        screen.update(&l_key, &state);
        assert!(screen.query_lab_visible);
    }

    #[test]
    fn query_lab_renders_exec_and_cache_counters() {
        let mut screen = SearchCockpitScreen::new();
        screen.search_exec_count = 3;
        screen.facet_rebuild_count = 1;
        screen.detail_cache_generation = 2;
        screen.preview_markdown_render_count.set(7);

        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 32, &mut pool);
        render_query_lab(&mut frame, Rect::new(0, 0, 120, 32), &screen);
        let text = buffer_to_text(&frame.buffer);
        assert!(text.contains("exec:3"), "query lab text: {text}");
        assert!(text.contains("facet_delta:1"), "query lab text: {text}");
        assert!(text.contains("md_renders:7"), "query lab text: {text}");
        assert!(text.contains("detail_gen:2"), "query lab text: {text}");
    }

    // ──────────────────────────────────────────────────────────────────
    // br-1xt0m.1.10.2: Explicit labels — no abbreviations or cryptic symbols
    // ──────────────────────────────────────────────────────────────────

    #[test]
    fn facet_labels_are_explicit_no_abbreviations() {
        // FieldScope labels should be self-descriptive
        assert_eq!(FieldScope::SubjectAndBody.label(), "Subject+Body");
        assert_eq!(FieldScope::SubjectOnly.label(), "Subject Only");
        assert_eq!(FieldScope::BodyOnly.label(), "Body Only");
    }

    #[test]
    fn ack_filter_labels_are_explicit() {
        assert_eq!(AckFilter::Any.label(), "Any");
        assert_eq!(AckFilter::Required.label(), "Required");
        assert_eq!(AckFilter::NotRequired.label(), "Not Required");
    }

    #[test]
    fn scope_mode_label_is_capitalized() {
        use mcp_agent_mail_db::search_recipes::ScopeMode;
        assert_eq!(ScopeMode::Global.label(), "Global");
        assert_eq!(ScopeMode::Project.label(), "Project");
        assert_eq!(ScopeMode::Product.label(), "Product");
    }

    // ──────────────────────────────────────────────────────────────────
    // br-1xt0m.1.10.3: Result/Inspector hierarchy and highlight strategy
    // ──────────────────────────────────────────────────────────────────

    #[test]
    fn result_row_has_styled_type_badge() {
        let entry = ResultEntry {
            id: 1,
            doc_kind: DocKind::Message,
            title: "Test".to_string(),
            body_preview: String::new(),
            context_snippet: String::new(),
            match_count: 0,
            full_body: None,
            rendered_body: None,
            score: None,
            importance: Some("urgent".to_string()),
            ack_required: None,
            created_ts: None,
            thread_id: None,
            from_agent: None,
            project_id: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
        };
        let row = SearchResultRow {
            entry,
            highlight_needles: Arc::new(Vec::new()),
            sort_direction: SortDirection::NewestFirst,
        };
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(60, 1, &mut pool);
        row.render(Rect::new(0, 0, 60, 1), &mut frame, false, 0);
        let text = buffer_to_text(&frame.buffer);
        // Should contain type badge [M] and importance !!
        assert!(text.contains("[M]"), "row text: {text}");
        assert!(text.contains("!!"), "row text: {text}");
    }

    #[test]
    fn detail_inspector_shows_explicit_type_label() {
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(60, 25, &mut pool);
        let entry = make_msg_entry();
        render_detail(
            &mut frame,
            Rect::new(0, 0, 60, 25),
            Some(&entry),
            &Cell::new(0),
            &[],
            None,
            None,
            None,
            true,
            DetailViewMode::Markdown,
            None,
            0,
            &Cell::new(0),
        );
        let text = buffer_to_text(&frame.buffer);
        // Should show "Message" not "Message" from Debug format
        assert!(text.contains("Message"), "detail text: {text}");
        // Should show full "Importance" label, not "Import."
        assert!(text.contains("Importance:"), "detail text: {text}");
    }

    #[test]
    fn detail_inspector_highlights_title() {
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(60, 25, &mut pool);
        let entry = make_msg_entry();
        let terms = vec![QueryTerm {
            text: "test".to_string(),
            kind: QueryTermKind::Word,
            negated: false,
        }];
        render_detail(
            &mut frame,
            Rect::new(0, 0, 60, 25),
            Some(&entry),
            &Cell::new(0),
            &terms,
            None,
            None,
            None,
            true,
            DetailViewMode::Markdown,
            None,
            0,
            &Cell::new(0),
        );
        let text = buffer_to_text(&frame.buffer);
        assert!(text.contains("Title:"), "detail text: {text}");
        assert!(text.contains("Test subject"), "detail text: {text}");
    }

    // ── Screen logic, density heuristics, and failure paths (br-1xt0m.1.13.8) ──

    #[test]
    fn facet_slot_next_round_trips() {
        let start = FacetSlot::Scope;
        let mut slot = start;
        for _ in 0..8 {
            slot = slot.next();
        }
        assert_eq!(slot, start, "8 next() calls should round-trip");
    }

    #[test]
    fn facet_slot_prev_round_trips() {
        let start = FacetSlot::Scope;
        let mut slot = start;
        for _ in 0..8 {
            slot = slot.prev();
        }
        assert_eq!(slot, start, "8 prev() calls should round-trip");
    }

    #[test]
    fn facet_slot_next_prev_inverse() {
        for slot in [
            FacetSlot::Scope,
            FacetSlot::DocKind,
            FacetSlot::Importance,
            FacetSlot::AckStatus,
            FacetSlot::SortOrder,
            FacetSlot::FieldScope,
            FacetSlot::SearchMode,
            FacetSlot::Explain,
        ] {
            assert_eq!(slot.next().prev(), slot, "next().prev() for {slot:?}");
            assert_eq!(slot.prev().next(), slot, "prev().next() for {slot:?}");
        }
    }

    #[test]
    fn focus_starts_at_result_list() {
        let screen = SearchCockpitScreen::new();
        assert_eq!(screen.focus, Focus::ResultList);
    }

    #[test]
    fn dock_drag_starts_idle() {
        let screen = SearchCockpitScreen::new();
        assert_eq!(screen.dock_drag, DockDragState::Idle);
    }

    #[test]
    fn query_help_and_lab_hidden_by_default() {
        let screen = SearchCockpitScreen::new();
        assert!(!screen.query_help_visible);
        assert!(!screen.query_lab_visible);
    }

    // ── G4 body propagation audit tests ─────────────────────────────

    #[test]
    fn sync_focused_event_propagates_full_body_for_message() {
        let mut screen = SearchCockpitScreen::new();
        let entry = make_msg_entry();
        let expected_body = entry.full_body.clone().unwrap();
        screen.results = vec![entry];
        screen.cursor = 0;
        screen.sync_focused_event();

        let event = screen
            .focused_synthetic
            .expect("should have synthetic event");
        match &event {
            crate::tui_events::MailEvent::MessageSent { body_md, .. } => {
                assert_eq!(
                    body_md, &expected_body,
                    "synthetic event must carry full_body from search result"
                );
            }
            other => panic!("expected MessageSent, got {other:?}"),
        }
    }

    #[test]
    fn sync_focused_event_falls_back_to_body_preview_when_no_full_body() {
        let mut screen = SearchCockpitScreen::new();
        let mut entry = make_msg_entry();
        entry.full_body = None;
        entry.body_preview = "short preview text".to_string();
        screen.results = vec![entry];
        screen.cursor = 0;
        screen.sync_focused_event();

        let event = screen
            .focused_synthetic
            .expect("should have synthetic event");
        match &event {
            crate::tui_events::MailEvent::MessageSent { body_md, .. } => {
                assert_eq!(
                    body_md, "short preview text",
                    "when full_body is None, should fall back to body_preview"
                );
            }
            other => panic!("expected MessageSent, got {other:?}"),
        }
    }

    #[test]
    fn sync_focused_event_agent_doc_kind_has_no_body_path() {
        let mut screen = SearchCockpitScreen::new();
        let entry = make_agent_entry();
        screen.results = vec![entry];
        screen.cursor = 0;
        screen.sync_focused_event();

        // Agent entries produce AgentRegistered events, not MessageSent
        let event = screen
            .focused_synthetic
            .expect("should have synthetic event");
        match &event {
            crate::tui_events::MailEvent::AgentRegistered { .. } => {
                // Agent events don't carry body content — correct
            }
            other => panic!("expected AgentRegistered for agent doc kind, got {other:?}"),
        }
    }

    // ── B8: DB context binding guardrail regression tests ─────────────

    #[test]
    fn b8_search_db_context_unavailable_starts_false() {
        let screen = SearchCockpitScreen::new();
        assert!(
            !screen.db_context_unavailable,
            "fresh screen should not be marked as db_context_unavailable"
        );
    }

    fn broken_db_state() -> std::sync::Arc<crate::tui_bridge::TuiSharedState> {
        crate::tui_bridge::TuiSharedState::new(&mcp_agent_mail_core::Config {
            database_url: "sqlite:////nonexistent/path/b8_test.sqlite3".to_string(),
            ..Default::default()
        })
    }

    #[test]
    fn b8_search_run_search_without_conn_sets_unavailable() {
        let state = broken_db_state();
        let mut screen = SearchCockpitScreen::new();

        screen.execute_search(&state);

        assert!(
            screen.db_context_unavailable,
            "run_search without DB connection should set db_context_unavailable"
        );
        assert!(
            screen.results.is_empty(),
            "results should be cleared on db unavailable"
        );

        // Verify diagnostic was emitted
        let diags = state.screen_diagnostics_since(0);
        let search_diag = diags
            .iter()
            .find(|(_, d)| d.screen == "search" && d.scope.contains("db_unavailable"));
        let (_, diag) = search_diag.expect("should emit db_unavailable diagnostic");
        assert!(
            diag.query_params.contains("preserved_stale=false"),
            "diagnostic should report non-preserved stale state: {}",
            diag.query_params
        );
        assert_eq!(diag.rendered_count, 0);
    }

    #[test]
    fn b8_search_run_search_without_conn_preserves_previous_results_for_same_signature() {
        let state = broken_db_state();
        let mut screen = SearchCockpitScreen::new();
        screen.results = vec![make_msg_entry()];
        screen.total_sql_rows = screen.results.len();
        screen.rebuild_result_rows();
        screen.cursor = 0;
        screen.detail_scroll.set(4);
        screen.last_loaded_search_signature = Some(screen.current_search_signature());

        screen.execute_search(&state);

        assert!(screen.db_context_unavailable);
        assert_eq!(screen.results.len(), 1);
        assert_eq!(screen.result_rows.len(), 1);
        assert_eq!(screen.cursor, 0);
        assert_eq!(screen.detail_scroll.get(), 4);

        let diags = state.screen_diagnostics_since(0);
        let (_, diag) = diags
            .iter()
            .find(|(_, d)| d.screen == "search" && d.scope.contains("db_unavailable"))
            .expect("should emit db_unavailable diagnostic");
        assert!(
            diag.query_params.contains("preserved_stale=true"),
            "diagnostic should report preserved stale state: {}",
            diag.query_params
        );
        assert_eq!(diag.rendered_count, 1);
    }

    #[test]
    fn b8_search_run_search_without_conn_clears_previous_results_for_new_signature() {
        let state = broken_db_state();
        let mut screen = SearchCockpitScreen::new();
        screen.results = vec![make_msg_entry()];
        screen.total_sql_rows = screen.results.len();
        screen.rebuild_result_rows();
        screen.cursor = 0;
        screen.detail_scroll.set(4);
        screen.last_loaded_search_signature = Some(screen.current_search_signature());
        screen.query_input.set_value("fresh query");

        screen.execute_search(&state);

        assert!(screen.db_context_unavailable);
        assert!(screen.results.is_empty());
        assert!(screen.result_rows.is_empty());
        assert_eq!(screen.cursor, 0);
        assert_eq!(screen.detail_scroll.get(), 0);
    }

    #[test]
    fn search_failure_preserves_previous_results_for_same_signature() {
        let state = crate::tui_bridge::TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = SearchCockpitScreen::new();
        screen.mailbox = Some(SearchMailbox {
            db: crate::ObservabilitySyncDb::live(
                DbConn::open_memory().unwrap(),
                ":memory:".to_owned(),
            ),
            source: state.terminal_mailbox(),
        });
        screen.db_conn_attempted = true;
        screen.results = vec![make_msg_entry()];
        screen.total_sql_rows = screen.results.len();
        screen.rebuild_result_rows();
        screen.cursor = 0;
        screen.detail_scroll.set(5);
        screen.last_loaded_search_signature = Some(screen.current_search_signature());
        screen.last_diagnostics = Some(SearchDegradedDiagnostics {
            degraded: true,
            fallback_mode: Some("previous".to_string()),
            timeout_stage: None,
            budget_tier: None,
            budget_exhausted: None,
            remediation_hint: Some("keep stale".to_string()),
        });
        let previous_diagnostics = screen.last_diagnostics.clone();

        screen.execute_search(&state);

        assert!(!screen.db_context_unavailable);
        assert_eq!(screen.results.len(), 1);
        assert_eq!(screen.result_rows.len(), 1);
        assert_eq!(screen.cursor, 0);
        assert_eq!(screen.detail_scroll.get(), 5);
        assert_eq!(screen.last_diagnostics, previous_diagnostics);
        assert!(
            screen
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("Search failed:")),
            "expected propagated search failure, got {:?}",
            screen.last_error
        );
    }

    #[test]
    fn search_messages_recent_preserves_unknown_sender_placeholder() {
        let conn = DbConn::open_memory().expect("open in-memory sqlite");
        conn.execute_raw(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY,
                 sender_id INTEGER NOT NULL,
                 subject TEXT NOT NULL,
                 importance TEXT NOT NULL,
                 ack_required INTEGER NOT NULL,
                 created_ts INTEGER NOT NULL,
                 thread_id TEXT,
                 body_md TEXT NOT NULL,
                 project_id INTEGER NOT NULL
             );",
        )
        .expect("init message search schema");
        conn.execute_sync(
            "INSERT INTO messages (id, sender_id, subject, importance, ack_required, created_ts, thread_id, body_md, project_id)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                Value::BigInt(7),
                Value::BigInt(404),
                Value::Text("Orphaned sender result".to_string()),
                Value::Text("normal".to_string()),
                Value::BigInt(0),
                Value::BigInt(1_700_000_000_000_000),
                Value::Text("thread-orphan".to_string()),
                Value::Text("body".to_string()),
                Value::BigInt(1),
            ],
        )
        .expect("insert message");

        let mut screen = SearchCockpitScreen::new();
        let results = screen
            .search_messages_recent(&conn, None, None)
            .expect("recent search succeeds");

        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].from_agent.as_deref(),
            Some(UNKNOWN_SENDER_DISPLAY)
        );
    }

    #[test]
    fn a_mailbox_that_could_not_be_opened_is_searched_once_it_can_be() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        mailbox.take_away();
        let mut screen = SearchCockpitScreen::new();
        screen.tick(0, &mailbox.state);
        assert!(screen.db_context_unavailable);
        assert!(screen.search_dirty);
        assert!(!screen.search_debounce.is_ready());

        // The poller has nothing new to tell; only the pause is over.
        mailbox.bring_back();
        screen.search_debounce.clear();
        mailbox.tick_until(&mut screen, "the hits", |screen| screen.results.len() > 2);
        assert!(!screen.db_context_unavailable);
        assert!(!screen.search_dirty);
    }

    #[test]
    fn a_mailbox_that_is_opened_anew_keeps_the_chosen_hit() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        let mut screen = SearchCockpitScreen::new();
        mailbox.tick_until(&mut screen, "the hits", |screen| screen.results.len() > 2);
        let row = screen
            .results
            .iter()
            .position(|entry| entry.title == "first plan")
            .expect("the first plan");
        assert!(row > 0);
        screen.cursor = row;
        screen.detail_scroll.set(3);

        // One more message above it, seen once the poller has opened the
        // mailbox again.
        let conn = mailbox.connect();
        conn.execute_raw(
            "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (4, 1, 1, 'latest', 'body four', 1700000180000000)",
        )
        .expect("one more message");
        mcp_agent_mail_db::close_db_conn(conn, "watched mailbox test");
        mailbox.publish();
        mailbox.tick_until(&mut screen, "the later message", |screen| {
            screen.results.iter().any(|entry| entry.title == "latest")
        });
        assert_eq!(screen.results[screen.cursor].title, "first plan");
        assert_eq!(screen.detail_scroll.get(), 3);
    }

    #[test]
    fn the_newest_mail_is_listed_with_ties_in_id_order_and_every_filter() {
        let conn = DbConn::open_memory().expect("open in-memory sqlite");
        conn.execute_raw(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY, sender_id INTEGER NOT NULL,
                 subject TEXT NOT NULL, importance TEXT NOT NULL,
                 ack_required INTEGER NOT NULL, created_ts INTEGER NOT NULL,
                 thread_id TEXT, body_md TEXT NOT NULL, project_id INTEGER NOT NULL
             );
             CREATE INDEX by_time ON messages(created_ts);
             INSERT INTO agents VALUES (1, 'GoldFox'), (2, '  ');",
        )
        .expect("schema");
        // Four messages a moment; 1..=4 the oldest, 401..=404 the newest.
        for id in 1..=404_i64 {
            conn.execute_raw(&format!(
                "INSERT INTO messages VALUES ({id}, {}, 's{id}', '{}', {}, {}, 't{}', 'b', 1)",
                1 + id % 3,
                if id % 2 == 0 { "high" } else { "normal" },
                id % 2,
                1000 + (id - 1) / 4,
                id % 5,
            ))
            .expect("message");
        }
        let mut screen = SearchCockpitScreen::new();
        let listed = |screen: &mut SearchCockpitScreen, filter: &str, order: &str| {
            let expected: Vec<i64> = conn
                .query_sync(
                    &format!(
                        "SELECT id FROM messages {filter} ORDER BY created_ts {order}, id ASC \
                         LIMIT {MAX_RESULTS}"
                    ),
                    &[],
                )
                .expect("expected order")
                .iter()
                .map(|row| row.get_named("id").expect("id"))
                .collect();
            let results = screen
                .search_messages_recent(&conn, None, None)
                .expect("recent mail");
            let ids: Vec<i64> = results.iter().map(|entry| entry.id).collect();
            assert_eq!(ids, expected, "{filter} {order}");
            for entry in &results {
                let sender = if entry.id % 3 == 0 {
                    "GoldFox"
                } else {
                    UNKNOWN_SENDER_DISPLAY
                };
                assert_eq!(entry.from_agent.as_deref(), Some(sender), "#{}", entry.id);
                assert_eq!(entry.title, format!("s{}", entry.id));
            }
            ids
        };
        let newest = listed(&mut screen, "", "DESC");
        assert_eq!(newest[..5], [401, 402, 403, 404, 397]);
        screen.sort_direction = SortDirection::OldestFirst;
        assert_eq!(listed(&mut screen, "", "ASC")[..5], [1, 2, 3, 4, 5]);
        screen.sort_direction = SortDirection::NewestFirst;

        // The cut falls into the middle of a moment.
        conn.execute_raw("UPDATE messages SET created_ts = 5000 WHERE id = 1")
            .expect("shift the cut");
        listed(&mut screen, "", "DESC");
        screen.importance_filter = ImportanceFilter::High;
        listed(&mut screen, "WHERE importance = 'high'", "DESC");
        screen.importance_filter = ImportanceFilter::Any;
        screen.thread_filter = Some("t3".to_string());
        assert_eq!(
            listed(&mut screen, "WHERE thread_id = 't3'", "DESC").len(),
            81
        );
    }

    #[test]
    fn scope_facet_narrows_every_result_kind_to_the_pinned_project_or_its_product() {
        let conn = DbConn::open_memory().expect("open in-memory sqlite");
        conn.execute_raw(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT, task_description TEXT, project_id INTEGER);
             CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL, human_key TEXT);
             CREATE TABLE products (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE product_project_links (product_id INTEGER, project_id INTEGER);
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY, sender_id INTEGER NOT NULL,
                 subject TEXT NOT NULL, importance TEXT NOT NULL,
                 ack_required INTEGER NOT NULL, created_ts INTEGER NOT NULL,
                 thread_id TEXT, body_md TEXT NOT NULL, project_id INTEGER NOT NULL
             );
             INSERT INTO projects VALUES (1, 'alpha', '/alpha'), (2, 'beta', '/beta'), (3, 'gamma', '/gamma');
             INSERT INTO agents VALUES (10, 'A', 'build', 1), (20, 'B', 'build', 2), (30, 'C', 'build', 3);
             INSERT INTO products VALUES (10, 'suite');
             INSERT INTO product_project_links VALUES (10, 1), (10, 2);
             INSERT INTO messages VALUES
                 (1, 0, 'a', 'normal', 0, 1, 't', 'b', 1),
                 (2, 0, 'b', 'normal', 0, 2, 't', 'b', 2),
                 (3, 0, 'c', 'normal', 0, 3, 't', 'b', 3);",
        )
        .expect("seed scope schema");
        let mut screen = SearchCockpitScreen::new();
        let search = |screen: &mut SearchCockpitScreen| -> Result<Vec<i64>, String> {
            let (project, product) = screen.resolve_scope(&conn)?;
            let mut ids: Vec<i64> = screen
                .search_messages_recent(&conn, project, product)?
                .iter()
                .map(|r| r.id)
                .collect();
            ids.sort_unstable();
            Ok(ids)
        };

        // Nothing selected yet: Project scope cannot guess a project.
        screen.cycle_scope();
        assert_eq!(screen.scope_mode, ScopeMode::Project);
        assert!(search(&mut screen).unwrap_err().contains("needs a project"));
        screen.cycle_scope();
        screen.cycle_scope();
        assert_eq!(screen.scope_mode, ScopeMode::Global);
        assert_eq!(search(&mut screen), Ok(vec![1, 2, 3]));

        // Select alpha's message: Project pins alpha, Product its product.
        screen.results = screen
            .search_messages_recent(&conn, None, None)
            .expect("global results");
        screen.cursor = screen.results.iter().position(|r| r.id == 1).unwrap();
        screen.cycle_scope();
        assert_eq!(search(&mut screen), Ok(vec![1]));
        assert_eq!(screen.scope_value_label(), "Project: alpha");
        screen.cycle_scope();
        assert_eq!(search(&mut screen), Ok(vec![1, 2]));
        assert_eq!(screen.scope_value_label(), "Product: suite");

        // gamma is in no product, and the scope says so instead of widening.
        screen.cycle_scope();
        screen.cursor = screen.results.iter().position(|r| r.id == 3).unwrap();
        screen.cycle_scope();
        assert_eq!(search(&mut screen), Ok(vec![3]));
        screen.cycle_scope();
        assert!(
            search(&mut screen)
                .unwrap_err()
                .contains("gamma belongs to no product")
        );

        let source =
            crate::tui_bridge::TuiSharedState::new(&mcp_agent_mail_core::Config::default())
                .terminal_mailbox();
        let mailbox = SearchMailbox {
            db: crate::ObservabilitySyncDb::live(conn, ":memory:".to_owned()),
            source,
        };
        screen.scope_project = Some(1);
        for kind in [
            DocKindFilter::Agents,
            DocKindFilter::Projects,
            DocKindFilter::All,
        ] {
            screen.doc_kind_filter = kind;
            for (scope, expected_projects) in [
                (ScopeMode::Global, &[1, 2, 3][..]),
                (ScopeMode::Project, &[1][..]),
                (ScopeMode::Product, &[1, 2][..]),
            ] {
                screen.scope_mode = scope;
                let rows = screen.search_current_view(&mailbox, "").unwrap();
                let kinds = if kind == DocKindFilter::All {
                    vec![DocKind::Agent, DocKind::Project, DocKind::Message]
                } else {
                    vec![kind.doc_kind().unwrap()]
                };
                for expected_kind in kinds {
                    let mut projects: Vec<_> = rows
                        .iter()
                        .filter(|r| r.doc_kind == expected_kind)
                        .map(|r| r.project_id.unwrap())
                        .collect();
                    projects.sort_unstable();
                    assert_eq!(projects, expected_projects, "{scope:?} {expected_kind:?}");
                }
            }
            screen.scope_project = None;
            assert!(
                screen
                    .search_current_view(&mailbox, "")
                    .unwrap_err()
                    .contains("needs a project")
            );
            screen.scope_project = Some(1);
        }
    }

    #[test]
    fn b8_search_allows_retry_after_conn_failure() {
        let state = broken_db_state();
        let mut screen = SearchCockpitScreen::new();

        screen.execute_search(&state);
        assert!(screen.db_context_unavailable);

        assert!(
            !screen.db_conn_attempted,
            "db_conn_attempted should be reset after failure to allow retry"
        );
    }
}

fn preset_modal_rect(area: Rect, width: u16, height: u16) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::new(area.x, area.y, 0, 0);
    }
    let width = width.clamp(24, area.width.saturating_sub(2));
    let height = height.clamp(6, area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect::new(x, y, width, height)
}

fn render_save_preset_dialog(
    frame: &mut Frame<'_>,
    area: Rect,
    name: &str,
    description: &str,
    active_field: SavePresetField,
) {
    if area.width < 36 || area.height < 8 {
        return;
    }
    let overlay = preset_modal_rect(area, 64, 9);
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = Block::default()
        .title("Save Search Preset")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border))
        .style(Style::default().fg(tp.text_primary).bg(tp.bg_overlay));
    let inner = block.inner(overlay);
    block.render(overlay, frame);
    if inner.height == 0 {
        return;
    }
    let name_marker = if active_field == SavePresetField::Name {
        ">"
    } else {
        " "
    };
    let desc_marker = if active_field == SavePresetField::Description {
        ">"
    } else {
        " "
    };
    let description = if description.is_empty() {
        "<optional>".to_string()
    } else {
        description.to_string()
    };
    let lines = vec![
        Line::from(Span::styled(
            "Enter save · Tab switch field · Esc cancel",
            crate::tui_theme::text_meta(&tp),
        )),
        Line::from(Span::raw(format!("{name_marker} Name: {name}"))),
        Line::from(Span::raw(format!(
            "{desc_marker} Description: {description}"
        ))),
    ];
    Paragraph::new(Text::from_lines(lines)).render(inner, frame);
}

fn render_load_preset_dialog(frame: &mut Frame<'_>, area: Rect, names: &[String], cursor: usize) {
    if area.width < 36 || area.height < 8 {
        return;
    }
    let overlay = preset_modal_rect(area, 64, 12);
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = Block::default()
        .title("Load Search Preset")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border))
        .style(Style::default().fg(tp.text_primary).bg(tp.bg_overlay));
    let inner = block.inner(overlay);
    block.render(overlay, frame);
    if inner.height == 0 {
        return;
    }
    let mut lines = vec![Line::from(Span::styled(
        "Enter apply · Del delete · j/k move · Esc cancel",
        crate::tui_theme::text_meta(&tp),
    ))];
    if names.is_empty() {
        lines.push(Line::from(Span::styled(
            "No saved presets for Search.",
            crate::tui_theme::text_warning(&tp),
        )));
    } else {
        let visible_rows = usize::from(inner.height.saturating_sub(2)).max(1);
        let start = cursor.saturating_sub(visible_rows.saturating_sub(1));
        let end = (start + visible_rows).min(names.len());
        for (idx, name) in names.iter().enumerate().take(end).skip(start) {
            let marker = if idx == cursor {
                crate::tui_theme::SELECTION_PREFIX
            } else {
                crate::tui_theme::SELECTION_PREFIX_EMPTY
            };
            lines.push(Line::from(Span::raw(format!("{marker}{name}"))));
        }
    }
    Paragraph::new(Text::from_lines(lines)).render(inner, frame);
}
