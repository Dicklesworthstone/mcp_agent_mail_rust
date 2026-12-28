//! Unified inbox/outbox explorer screen.
//!
//! Provides a cross-project mailbox browser with direction-aware filtering,
//! multiple sort modes, grouping, and ack-status filters.  Reuses type
//! definitions from [`mcp_agent_mail_db::mail_explorer`] for consistency
//! with the MCP tool surface.

pub(crate) mod deliveries;

use asupersync::Outcome;
use ftui::layout::{Breakpoint, Constraint, Flex, Rect, ResponsiveLayout};
use ftui::text::{Line, Text};
use ftui::widgets::Widget;
use ftui::widgets::block::Block;
use ftui::widgets::borders::BorderType;
use ftui::widgets::paragraph::Paragraph;
use ftui::{Event, Frame, KeyCode, KeyEventKind, Style};
use ftui_runtime::program::Cmd;
use ftui_widgets::StatefulWidget;
use ftui_widgets::input::TextInput;
use ftui_widgets::virtualized::{RenderItem, VirtualizedList, VirtualizedListState};
use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::time::Instant;

use mcp_agent_mail_db::DbConn;
use mcp_agent_mail_db::mail_explorer::{AckFilter, Direction, ExplorerStats, GroupMode, SortMode};
use mcp_agent_mail_db::sqlmodel::{Row, Value};
use mcp_agent_mail_db::timestamps::{micros_to_iso, now_micros};

use crate::tui_bridge::{ScreenDiagnosticSnapshot, TuiSharedState};
use crate::tui_hit_regions::PaneAction;
use crate::tui_screens::{
    BackgroundRead, DeepLinkTarget, HelpEntry, MailScreen, MailScreenMsg, SearchDebounce,
    SearchMailbox,
};

// ──────────────────────────────────────────────────────────────────────
// Constants
// ──────────────────────────────────────────────────────────────────────

const MAX_ENTRIES: usize = 200;

fn sanitize_diagnostic_value(value: &str) -> String {
    value
        .replace(['\n', '\r', ';', ','], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
const MAX_TEXT_FILTER_IDS: usize = 600;
const MAX_CANDIDATE_MESSAGES_DEFAULT: usize = 256;
const MAX_CANDIDATE_MESSAGES_FILTERED: usize = 2048;

/// Default SLA threshold for overdue acks: 30 minutes in microseconds.
const ACK_SLA_THRESHOLD_MICROS: i64 = 30 * 60 * 1_000_000;

#[derive(Debug, Clone)]
struct DetailBodyCache {
    message_id: i64,
    body_hash: u64,
    theme_key: &'static str,
    rendered: Text<'static>,
}

thread_local! {
    static DETAIL_BODY_CACHE: RefCell<Option<DetailBodyCache>> = const { RefCell::new(None) };
}

// ──────────────────────────────────────────────────────────────────────
// Focus and filter rail
// ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    SearchBar,
    FilterRail,
    ResultList,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilterSlot {
    Direction,
    Sort,
    Group,
    Ack,
}

impl FilterSlot {
    const fn next(self) -> Self {
        match self {
            Self::Direction => Self::Sort,
            Self::Sort => Self::Group,
            Self::Group => Self::Ack,
            Self::Ack => Self::Direction,
        }
    }

    const fn prev(self) -> Self {
        match self {
            Self::Direction => Self::Ack,
            Self::Sort => Self::Direction,
            Self::Group => Self::Sort,
            Self::Ack => Self::Group,
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Cycling helpers for mail_explorer types
// ──────────────────────────────────────────────────────────────────────

const fn next_direction(d: Direction) -> Direction {
    match d {
        Direction::All => Direction::Inbound,
        Direction::Inbound => Direction::Outbound,
        Direction::Outbound => Direction::All,
    }
}

const fn next_sort(s: SortMode) -> SortMode {
    match s {
        SortMode::DateDesc => SortMode::DateAsc,
        SortMode::DateAsc => SortMode::ImportanceDesc,
        SortMode::ImportanceDesc => SortMode::AgentAlpha,
        SortMode::AgentAlpha => SortMode::DateDesc,
    }
}

const fn next_group(g: GroupMode) -> GroupMode {
    match g {
        GroupMode::None => GroupMode::Project,
        GroupMode::Project => GroupMode::Thread,
        GroupMode::Thread => GroupMode::Agent,
        GroupMode::Agent => GroupMode::None,
    }
}

const fn next_ack(a: AckFilter) -> AckFilter {
    match a {
        AckFilter::All => AckFilter::PendingAck,
        AckFilter::PendingAck => AckFilter::Acknowledged,
        AckFilter::Acknowledged => AckFilter::Unread,
        AckFilter::Unread => AckFilter::All,
    }
}

const fn direction_label(d: Direction) -> &'static str {
    match d {
        Direction::All => "All",
        Direction::Inbound => "Inbox",
        Direction::Outbound => "Outbox",
    }
}

const fn sort_label(s: SortMode) -> &'static str {
    match s {
        SortMode::DateDesc => "Newest",
        SortMode::DateAsc => "Oldest",
        SortMode::ImportanceDesc => "Priority",
        SortMode::AgentAlpha => "Agent A-Z",
    }
}

const fn group_label(g: GroupMode) -> &'static str {
    match g {
        GroupMode::None => "Flat",
        GroupMode::Project => "Project",
        GroupMode::Thread => "Thread",
        GroupMode::Agent => "Agent",
    }
}

const fn ack_label(a: AckFilter) -> &'static str {
    match a {
        AckFilter::All => "All",
        AckFilter::PendingAck => "Pending",
        AckFilter::Acknowledged => "Ack'd",
        AckFilter::Unread => "Unread",
    }
}

// ──────────────────────────────────────────────────────────────────────
// Display entry (lightweight for TUI)
// ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct DisplayEntry {
    message_id: i64,
    project_slug: String,
    sender_name: String,
    to_agents: String,
    subject: String,
    topic: Option<String>,
    body_md: String,
    body_preview: String,
    thread_id: Option<String>,
    importance: String,
    ack_required: bool,
    created_ts: i64,
    direction: Direction,
    read_ts: Option<i64>,
    ack_ts: Option<i64>,
}

#[derive(Debug, Clone, Default)]
struct RecipientStatus {
    read_ts: Option<i64>,
    ack_ts: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExplorerQuerySignature {
    agent_filter: String,
    agent_project: Option<String>,
    direction: Direction,
    sort_mode: SortMode,
    group_mode: GroupMode,
    ack_filter: AckFilter,
    text_filter: String,
}

/// Wrapper for `VirtualizedList` rendering of explorer results.
#[derive(Debug, Clone)]
struct ExplorerDisplayRow {
    entry: DisplayEntry,
}

impl RenderItem for ExplorerDisplayRow {
    fn render(&self, area: Rect, frame: &mut Frame, selected: bool, _skip_rows: u16) {
        use ftui::text::{Line, Span};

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

        // Direction badge
        let dir_badge = match self.entry.direction {
            Direction::Inbound => "\u{2190}",  // ←
            Direction::Outbound => "\u{2192}", // →
            Direction::All => " ",
        };

        // Importance badge
        let imp_badge = match self.entry.importance.as_str() {
            "urgent" => "!!",
            "high" => "!",
            _ => " ",
        };

        // Ack badge
        let ack_badge = if self.entry.ack_required {
            if self.entry.ack_ts.is_some() {
                "\u{2713}" // ✓
            } else {
                "?"
            }
        } else {
            " "
        };

        // Time column
        let time = {
            let iso = micros_to_iso(self.entry.created_ts);
            if iso.len() >= 19 {
                iso[11..19].to_string()
            } else {
                iso
            }
        };

        // Build prefix
        let prefix = format!(
            "{marker}{dir_badge}{imp_badge:>2}{ack_badge} #{:<5} {time:>8} ",
            self.entry.message_id
        );
        let prefix_len = prefix.chars().count();

        // Title with remaining space
        let title_space = w.saturating_sub(prefix_len);
        let title = truncate_str(&self.entry.subject, title_space);

        // Build line
        let mut line = Line::from_spans([Span::raw(prefix), Span::raw(title)]);
        if selected {
            line.apply_base_style(cursor_style);
        }

        ftui::widgets::paragraph::Paragraph::new(ftui::text::Text::from_line(line))
            .render(area, frame);
    }

    fn height(&self) -> u16 {
        1
    }
}

// ──────────────────────────────────────────────────────────────────────
// Pressure board data
// ──────────────────────────────────────────────────────────────────────

/// An overdue ack-required message that has exceeded the SLA threshold.
#[derive(Debug, Clone)]
struct AckPressureCard {
    agent_name: String,
    project_slug: String,
    count: usize,
    oldest_ts: i64,
    age_minutes: i64,
}

/// Unread message concentration for a specific agent/project.
#[derive(Debug, Clone)]
struct UnreadPressureCard {
    agent_name: String,
    project_slug: String,
    unread_count: usize,
    total_inbound: usize,
}

/// A file reservation that is near expiry or represents a hotspot.
#[derive(Debug, Clone)]
struct ReservationPressureCard {
    agent_name: String,
    project_slug: String,
    path_pattern: String,
    ttl_remaining_minutes: i64,
    exclusive: bool,
}

/// Aggregate pressure board state.
#[derive(Debug, Clone, Default)]
struct PressureBoard {
    overdue_acks: Vec<AckPressureCard>,
    unread_hotspots: Vec<UnreadPressureCard>,
    reservation_pressure: Vec<ReservationPressureCard>,
    computed_at: i64,
}

impl PressureBoard {
    const fn total_cards(&self) -> usize {
        self.overdue_acks.len() + self.unread_hotspots.len() + self.reservation_pressure.len()
    }

    const fn is_empty(&self) -> bool {
        self.total_cards() == 0
    }
}

// ──────────────────────────────────────────────────────────────────────
// MailExplorerScreen
// ──────────────────────────────────────────────────────────────────────

/// Unified inbox/outbox explorer with direction, sort, group, and ack filters.
#[allow(clippy::struct_excessive_bools)]
pub struct MailExplorerScreen {
    // Filter state
    agent_filter: String,
    /// The project that agent is in, if the link named it.
    agent_project: Option<String>,
    direction: Direction,
    sort_mode: SortMode,
    group_mode: GroupMode,
    ack_filter: AckFilter,

    // Search
    search_input: TextInput,

    // Results
    entries: Vec<DisplayEntry>,
    cursor: usize,
    detail_scroll: usize,
    last_detail_max_scroll: std::cell::Cell<usize>,
    hits: crate::tui_hit_regions::PaneHits,

    // Stats
    stats: ExplorerStats,

    // Focus
    focus: Focus,
    active_filter: FilterSlot,

    // DB/search state
    mailbox: Option<SearchMailbox>,
    /// Where the mailbox was last opened, or tried to be.
    tried_source: crate::TerminalMailbox,
    db_context_unavailable: bool,
    last_error: Option<String>,
    search_debounce: SearchDebounce,
    search_dirty: bool,

    // Pressure board
    pressure_mode: bool,
    pressure_board: PressureBoard,
    pressure_cursor: usize,
    pressure_dirty: bool,
    pressure_read: BackgroundRead<crate::TerminalMailbox, PressureCount>,
    /// When a count last failed, and why.
    pressure_failed: Option<(Instant, String)>,

    /// Synthetic event for the focused message (palette quick actions).
    focused_synthetic: Option<crate::tui_events::MailEvent>,

    /// `VirtualizedList` state for O(1) scrolling.
    list_state: RefCell<VirtualizedListState>,
    /// Whether the detail panel is visible on wide screens (user toggle).
    detail_visible: bool,
    /// Last observed data generation for dirty-state tracking.
    last_data_gen: super::DataGeneration,

    /// Cached text filter IDs: (`search_text`, result).
    /// Avoids re-creating pool/runtime/Cx when only direction/sort/ack changed.
    cached_text_filter: Option<(String, std::collections::HashSet<i64>)>,
    /// Query/filter signature that produced the last successfully loaded DB-backed result set.
    last_loaded_query_signature: Option<ExplorerQuerySignature>,
    /// Cursor position at last `sync_focused_event` call, avoids rebuild when unchanged.
    last_synced_cursor: Option<usize>,
}

impl MailExplorerScreen {
    #[must_use]
    pub fn new() -> Self {
        Self {
            agent_filter: String::new(),
            agent_project: None,
            direction: Direction::All,
            sort_mode: SortMode::DateDesc,
            group_mode: GroupMode::None,
            ack_filter: AckFilter::All,
            search_input: TextInput::new()
                .with_placeholder("Filter messages... (/ to focus)")
                .with_focused(false),
            entries: Vec::new(),
            cursor: 0,
            detail_scroll: 0,
            last_detail_max_scroll: std::cell::Cell::new(0),
            hits: crate::tui_hit_regions::PaneHits::default(),
            stats: ExplorerStats::default(),
            focus: Focus::ResultList,
            active_filter: FilterSlot::Direction,
            mailbox: None,
            tried_source: crate::TerminalMailbox::Unreadable,
            db_context_unavailable: false,
            last_error: None,
            search_debounce: SearchDebounce::default(),
            search_dirty: true,

            pressure_mode: false,
            pressure_board: PressureBoard::default(),
            pressure_cursor: 0,
            pressure_dirty: true,
            pressure_read: BackgroundRead::default(),
            pressure_failed: None,

            focused_synthetic: None,
            list_state: RefCell::new(VirtualizedListState::default()),
            detail_visible: true,
            last_data_gen: super::DataGeneration::stale(),
            cached_text_filter: None,
            last_loaded_query_signature: None,
            last_synced_cursor: None,
        }
    }

    /// Sync the `VirtualizedListState` selection with the current cursor.
    fn sync_list_state(&self) {
        let mut state = self.list_state.borrow_mut();
        if self.entries.is_empty() {
            state.select(None);
        } else {
            state.select(Some(self.cursor));
        }
    }

    /// Rebuild the synthetic `MailEvent` for the currently selected message.
    /// Only rebuilds when the cursor position or entry count changes.
    fn sync_focused_event(&mut self) {
        let effective_cursor = if self.entries.is_empty() {
            None
        } else {
            Some(self.cursor)
        };
        if self.last_synced_cursor == effective_cursor {
            return;
        }
        self.last_synced_cursor = effective_cursor;
        self.focused_synthetic = self.entries.get(self.cursor).map(|e| {
            crate::tui_events::MailEvent::message_sent(
                e.message_id,
                &e.sender_name,
                e.to_agents
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(String::from)
                    .collect(),
                &e.subject,
                e.thread_id.as_deref().unwrap_or(""),
                &e.project_slug,
                &e.body_md,
            )
        });
    }

    fn ensure_db_conn(&mut self, state: &TuiSharedState) {
        let source = state.terminal_mailbox();
        let same_mailbox = match &self.mailbox {
            Some(mailbox) if !source.supersedes(&mailbox.source) => return,
            Some(mailbox) => source.is_same_mailbox(&mailbox.source),
            None => false,
        };
        if !same_mailbox && self.mailbox.take().is_some() {
            self.cached_text_filter = None;
            self.clear_entries();
            self.pressure_board = PressureBoard::default();
            self.pressure_dirty = true;
        }
        self.tried_source = source.clone();
        match SearchMailbox::open(source, "explorer screen") {
            Ok(Some(mailbox)) => {
                if self.mailbox.replace(mailbox).is_some() {
                    // The same mailbox, opened anew: its rows stay on screen
                    // until they have been read again.
                    self.cached_text_filter = None;
                    self.pressure_dirty = true;
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(error = %error, "explorer screen db bind failed");
            }
        }
        self.db_context_unavailable = self.mailbox.is_none();
    }

    fn current_query_signature(&self) -> ExplorerQuerySignature {
        ExplorerQuerySignature {
            agent_filter: self.agent_filter.clone(),
            agent_project: self.agent_project.clone(),
            direction: self.direction,
            sort_mode: self.sort_mode,
            group_mode: self.group_mode,
            ack_filter: self.ack_filter,
            text_filter: self.search_input.value().trim().to_string(),
        }
    }

    fn clear_entries(&mut self) {
        self.entries.clear();
        self.stats = ExplorerStats::default();
        self.cursor = 0;
        self.detail_scroll = 0;
        self.last_loaded_query_signature = None;
        self.last_synced_cursor = None;
        self.focused_synthetic = None;
    }

    fn load_entries(&mut self, text_filter: &str) -> Result<Vec<DisplayEntry>, String> {
        let mailbox = self
            .mailbox
            .as_ref()
            .ok_or_else(|| "database connection unavailable".to_string())?;
        // Reuse search IDs across direction/sort/ack changes only within
        // this mailbox and data generation.
        if text_filter.is_empty() {
            self.cached_text_filter = None;
        } else if self
            .cached_text_filter
            .as_ref()
            .is_none_or(|(query, _)| query != text_filter)
        {
            let ids = Self::resolve_text_filter_message_ids(mailbox, text_filter)?;
            self.cached_text_filter = Some((text_filter.to_owned(), ids));
        }
        let conn = mailbox.db.conn();
        let text_match_ids = self.cached_text_filter.as_ref().map(|(_, ids)| ids);
        let candidate_ids = self.recent_candidate_message_ids(conn, text_match_ids)?;
        let mut all_entries = Vec::new();
        if self.direction != Direction::Outbound {
            all_entries.extend(self.fetch_inbound(conn, Some(&candidate_ids))?);
        }
        if self.direction != Direction::Inbound {
            all_entries.extend(self.fetch_outbound(conn, Some(&candidate_ids))?);
        }
        Ok(all_entries)
    }

    fn read_again_later(&mut self) {
        self.search_dirty = true;
        self.search_debounce.defer_for(super::FAILED_READ_PAUSE);
    }

    fn entries_failed(
        &mut self,
        state: &TuiSharedState,
        query_signature: &ExplorerQuerySignature,
        error: String,
    ) {
        // Stale rows and their quick actions are valid only for
        // the same mailbox, text, direction, agent and filters.
        let preserve_previous = !self.entries.is_empty()
            && self.last_loaded_query_signature.as_ref() == Some(query_signature); // ubs:ignore — a query key, not a secret
        if !preserve_previous {
            self.clear_entries();
        }
        if self.db_context_unavailable {
            self.emit_db_unavailable_diagnostic(state, &error, preserve_previous);
        }
        // A busy database passes, and a quiet mailbox gives no other reason
        // to read again.
        if mcp_agent_mail_db::is_lock_error(&error) {
            self.read_again_later();
        }
        self.last_error = Some(error);
    }

    fn execute_query(&mut self, state: &TuiSharedState) {
        let query_signature = self.current_query_signature();
        self.ensure_db_conn(state);
        self.search_dirty = false;
        self.search_debounce.clear();
        if SearchMailbox::is_behind(self.mailbox.as_ref(), &self.tried_source) {
            self.read_again_later();
        }
        let mut all_entries = match self.load_entries(&query_signature.text_filter) {
            Ok(entries) => entries,
            Err(error) => {
                self.entries_failed(state, &query_signature, error);
                return;
            }
        };

        // Compute stats
        self.stats = compute_stats(&all_entries);

        // Sort
        sort_entries(&mut all_entries, self.sort_mode);

        // Track raw count before truncation for diagnostics
        let raw_count = u64::try_from(all_entries.len()).unwrap_or(u64::MAX);

        // Truncate
        all_entries.truncate(MAX_ENTRIES);
        group_entries(&mut all_entries, self.group_mode);
        self.entries = all_entries;

        let rendered_count = u64::try_from(self.entries.len()).unwrap_or(u64::MAX);
        let dropped_count = raw_count.saturating_sub(rendered_count);
        let agent_filter = sanitize_diagnostic_value(&self.agent_filter);
        let agent_filter = if agent_filter.is_empty() {
            "all".to_string()
        } else {
            agent_filter
        };
        let text_filter_diag = sanitize_diagnostic_value(&query_signature.text_filter);

        let cfg = state.config_snapshot();
        let transport_mode = cfg.transport_mode().to_string();
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "explorer".to_string(),
            scope: "mailbox.explorer".to_string(),
            query_params: format!(
                "agent={agent_filter};direction={:?};sort={:?};ack={:?};group={:?};text_filter={text_filter_diag}",
                self.direction, self.sort_mode, self.ack_filter, self.group_mode,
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

        // Clamp cursor
        if self.entries.is_empty() {
            self.cursor = 0;
        } else {
            self.cursor = self.cursor.min(self.entries.len() - 1);
        }
        self.detail_scroll = 0;
        self.last_error = None;
        self.last_loaded_query_signature = Some(query_signature);
        self.last_synced_cursor = None; // force focused event rebuild with new entries
        self.focused_synthetic = None;
    }

    #[allow(clippy::unused_self)] // consistent signature across screens
    fn emit_db_unavailable_diagnostic(
        &self,
        state: &TuiSharedState,
        reason: &str,
        preserved_stale: bool,
    ) {
        let reason = sanitize_diagnostic_value(reason);
        let rendered_count = if preserved_stale {
            self.entries.len()
        } else {
            0
        };
        let rendered_count = u64::try_from(rendered_count).unwrap_or(u64::MAX);
        let cfg = state.config_snapshot();
        let transport_mode = cfg.transport_mode().to_string();
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "explorer".to_string(),
            scope: "mailbox.explorer.db_unavailable".to_string(),
            query_params: format!(
                "filter=db_context_unavailable;reason={reason};preserved_stale={preserved_stale}"
            ),
            raw_count: 0,
            rendered_count,
            dropped_count: 0,
            timestamp_micros: chrono::Utc::now().timestamp_micros(),
            db_url: cfg.database_url,
            storage_root: cfg.storage_root,
            transport_mode,
            auth_enabled: cfg.auth_enabled,
        });
    }

    fn resolve_text_filter_message_ids(
        mailbox: &SearchMailbox,
        text_filter: &str,
    ) -> Result<std::collections::HashSet<i64>, String> {
        let pool = mailbox.query_pool()?;
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .map_err(|e| format!("search filter runtime init failed: {e}"))?;
        let cx = runtime.request_cx_with_budget(asupersync::Budget::INFINITE);

        let query = mcp_agent_mail_db::search_planner::SearchQuery {
            text: text_filter.to_string(),
            doc_kind: mcp_agent_mail_db::search_planner::DocKind::Message,
            ranking: mcp_agent_mail_db::search_planner::RankingMode::Recency,
            limit: Some(MAX_TEXT_FILTER_IDS),
            ..Default::default()
        };

        match runtime.block_on(async {
            mcp_agent_mail_db::search_service::execute_search_simple(&cx, &pool, &query).await
        }) {
            Outcome::Ok(response) => {
                let ids = response
                    .results
                    .into_iter()
                    .map(|result| result.id)
                    .collect();
                Ok(ids)
            }
            Outcome::Err(e) => Err(format!("search filter query failed: {e}")),
            Outcome::Cancelled(_) => Err("search filter query cancelled".to_string()),
            Outcome::Panicked(p) => Err(format!("search filter query panicked: {p}")),
        }
    }

    /// Read the pressure board anew. It counts over all mail, so that happens
    /// beside the drawing thread; without a poller, here and now.
    fn refresh_pressure_board(&mut self, state: &TuiSharedState) {
        let source = state.terminal_mailbox();
        if source.is_unwatched() {
            let board = read_pressure_board(&source);
            self.apply_pressure_board(state, board);
        } else if !self
            .pressure_read
            .start("explorer-pressure", source, read_pressure_board)
        {
            return;
        }
        self.pressure_dirty = false;
    }

    fn apply_pressure_board(
        &mut self,
        state: &TuiSharedState,
        count: Result<PressureCount, String>,
    ) {
        match count {
            Ok((board, missing)) => {
                // The last full count, with its time, says more than a part.
                if missing.is_none() || self.pressure_board.computed_at == 0 {
                    self.pressure_cursor = self
                        .pressure_cursor
                        .min(board.total_cards().saturating_sub(1));
                    self.pressure_board = board;
                }
                self.pressure_failed = missing.map(|error| (Instant::now(), error));
            }
            Err(error) => {
                self.emit_db_unavailable_diagnostic(state, &error, false);
                self.pressure_failed = Some((Instant::now(), error));
            }
        }
    }

    fn query_overdue_acks(conn: &DbConn, now: i64) -> Result<Vec<AckPressureCard>, String> {
        let threshold = now - ACK_SLA_THRESHOLD_MICROS;

        let sql = "SELECT r.agent_id AS raw_agent_id, m.project_id AS raw_project_id, \
                   COUNT(*) AS cnt, MIN(m.created_ts) AS oldest_ts \
                   FROM message_recipients r \
                   JOIN messages m ON m.id = r.message_id \
                   WHERE m.ack_required = 1 AND r.ack_ts IS NULL \
                   AND m.created_ts < ?1 \
                   GROUP BY r.agent_id, m.project_id \
                   ORDER BY oldest_ts ASC \
                   LIMIT 50";

        let rows = conn
            .query_sync(sql, &[Value::BigInt(threshold)])
            .map_err(|e| format!("Overdue acks query: {e}"))?;
        let (agents, projects) = pressure_labels(conn, &rows)?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let oldest_ts: i64 = row.get_named("oldest_ts").ok()?;
                let age_micros = now.saturating_sub(oldest_ts);
                Some(AckPressureCard {
                    agent_name: agent_label(&agents, row, "raw_agent_id"),
                    project_slug: project_label(&projects, row, "raw_project_id"),
                    count: count_in(row, "cnt"),
                    oldest_ts,
                    age_minutes: age_micros / 60_000_000,
                })
            })
            .collect())
    }

    fn query_unread_hotspots(conn: &DbConn) -> Result<Vec<UnreadPressureCard>, String> {
        let sql = "SELECT r.agent_id AS raw_agent_id, m.project_id AS raw_project_id, \
                   COUNT(CASE WHEN r.read_ts IS NULL THEN 1 END) AS unread_count, \
                   COUNT(*) AS total_inbound \
                   FROM message_recipients r \
                   JOIN messages m ON m.id = r.message_id \
                   GROUP BY r.agent_id, m.project_id \
                   HAVING unread_count > 0 \
                   ORDER BY unread_count DESC \
                   LIMIT 50";

        let rows = conn
            .query_sync(sql, &[])
            .map_err(|e| format!("Unread hotspots query: {e}"))?;
        let (agents, projects) = pressure_labels(conn, &rows)?;
        Ok(rows
            .iter()
            .map(|row| UnreadPressureCard {
                agent_name: agent_label(&agents, row, "raw_agent_id"),
                project_slug: project_label(&projects, row, "raw_project_id"),
                unread_count: count_in(row, "unread_count"),
                total_inbound: count_in(row, "total_inbound"),
            })
            .collect())
    }

    fn query_reservation_pressure(
        conn: &DbConn,
        now: i64,
    ) -> Result<Vec<ReservationPressureCard>, String> {
        let sql = format!(
            "SELECT fr.path_pattern, fr.\"exclusive\", fr.expires_ts, \
               fr.agent_id AS raw_agent_id, fr.project_id AS raw_project_id \
               FROM file_reservations fr \
               WHERE ({}) AND fr.expires_ts > ?1 \
               ORDER BY fr.expires_ts ASC \
               LIMIT 50",
            mcp_agent_mail_db::queries::active_reservation_predicate_for("fr")
        );

        let rows = conn
            .query_sync(&sql, &[Value::BigInt(now)])
            .map_err(|e| format!("Reservation pressure query: {e}"))?;
        let (agents, projects) = pressure_labels(conn, &rows)?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let expires_ts: i64 = row.get_named("expires_ts").ok()?;
                let remaining_micros = expires_ts.saturating_sub(now);
                Some(ReservationPressureCard {
                    agent_name: agent_label(&agents, row, "raw_agent_id"),
                    project_slug: project_label(&projects, row, "raw_project_id"),
                    path_pattern: row.get_named("path_pattern").unwrap_or_default(),
                    ttl_remaining_minutes: remaining_micros / 60_000_000,
                    exclusive: row.get_named::<i64>("exclusive").is_ok_and(|v| v != 0),
                })
            })
            .collect())
    }

    /// The agents the list is narrowed to, or `None` for everyone's mail.
    fn filtered_agent_ids(
        &self,
        conn: &DbConn,
    ) -> Result<Option<std::collections::BTreeSet<i64>>, String> {
        resolve_agent_ids_by_name(conn, &self.agent_filter, self.agent_project.as_deref())
    }

    fn fetch_inbound(
        &self,
        conn: &DbConn,
        candidate_ids: Option<&std::collections::HashSet<i64>>,
    ) -> Result<Vec<DisplayEntry>, String> {
        let recipient_agent_ids = self.filtered_agent_ids(conn)?;
        let candidates = self.candidates(conn, candidate_ids)?;
        let statuses =
            self.recipient_status_by_message(conn, &candidates, recipient_agent_ids.as_ref())?;
        entries_of(conn, candidates, Direction::Inbound, Some(&statuses))
    }

    fn fetch_outbound(
        &self,
        conn: &DbConn,
        candidate_ids: Option<&std::collections::HashSet<i64>>,
    ) -> Result<Vec<DisplayEntry>, String> {
        let sender_agent_ids = self.filtered_agent_ids(conn)?;
        let mut candidates = self.candidates(conn, candidate_ids)?;
        if let Some(senders) = &sender_agent_ids {
            candidates.retain(|message| senders.contains(&message.sender_id));
        }
        // Ack and read state belong to recipients: a sent message matches
        // when any of its recipients is in that state (e.g. still owes an ack).
        let statuses = if self.ack_filter == AckFilter::All {
            None
        } else {
            Some(self.recipient_status_by_message(conn, &candidates, None)?)
        };
        entries_of(conn, candidates, Direction::Outbound, statuses.as_ref())
    }

    /// The candidate messages this ack filter can show, newest first, with only
    /// what the other filters need.
    fn candidates(
        &self,
        conn: &DbConn,
        candidate_ids: Option<&std::collections::HashSet<i64>>,
    ) -> Result<Vec<CandidateMessage>, String> {
        let recent;
        let ids = if let Some(ids) = candidate_ids {
            ids
        } else {
            recent = self.recent_candidate_message_ids(conn, None)?;
            &recent
        };
        let mut ids: Vec<_> = ids.iter().copied().collect();
        ids.sort_unstable();
        let mut candidates: Vec<_> =
            deliveries::message_rows(conn, &ids, "id, sender_id, ack_required, created_ts")?
                .iter()
                .filter_map(|row| {
                    Some(CandidateMessage {
                        id: row.get_named("id").ok()?,
                        sender_id: row.get_named("sender_id").unwrap_or(0),
                        ack_required: row.get_named::<i64>("ack_required").is_ok_and(|v| v != 0),
                        created_ts: row.get_named("created_ts").ok()?,
                    })
                })
                .collect();
        if matches!(
            self.ack_filter,
            AckFilter::PendingAck | AckFilter::Acknowledged
        ) {
            candidates.retain(|message| message.ack_required);
        }
        candidates
            .sort_unstable_by_key(|message| std::cmp::Reverse((message.created_ts, message.id)));
        Ok(candidates)
    }

    /// Read and ack state of each candidate that has a recipient in the state
    /// the filter asks for, taken over just those recipients.
    fn recipient_status_by_message(
        &self,
        conn: &DbConn,
        candidates: &[CandidateMessage],
        agent_ids: Option<&std::collections::BTreeSet<i64>>,
    ) -> Result<std::collections::HashMap<i64, RecipientStatus>, String> {
        let mut statuses = std::collections::HashMap::new();
        if agent_ids.is_some_and(std::collections::BTreeSet::is_empty) {
            return Ok(statuses);
        }
        let mut ids: Vec<_> = candidates.iter().map(|message| message.id).collect();
        ids.sort_unstable();
        for delivery in deliveries::of_messages(conn, &ids, agent_ids)? {
            let matches = match self.ack_filter {
                AckFilter::All => true,
                AckFilter::PendingAck => delivery.ack_ts.is_none(),
                AckFilter::Acknowledged => delivery.ack_ts.is_some(),
                AckFilter::Unread => delivery.read_ts.is_none(),
            };
            if !matches {
                continue;
            }
            statuses
                .entry(delivery.message_id)
                .and_modify(|status: &mut RecipientStatus| {
                    // Unread, or not acknowledged, while any of them still is.
                    status.read_ts = later_unless_missing(status.read_ts, delivery.read_ts);
                    status.ack_ts = later_unless_missing(status.ack_ts, delivery.ack_ts);
                })
                .or_insert(RecipientStatus {
                    read_ts: delivery.read_ts,
                    ack_ts: delivery.ack_ts,
                });
        }
        Ok(statuses)
    }

    /// The newest messages, or the newest of those a text search found.
    fn recent_candidate_message_ids(
        &self,
        conn: &DbConn,
        text_match_ids: Option<&std::collections::HashSet<i64>>,
    ) -> Result<std::collections::HashSet<i64>, String> {
        let mut conditions = Vec::new();
        let mut params = Vec::new();
        if !append_message_id_filter_for_column("id", &mut conditions, &mut params, text_match_ids)
        {
            return Ok(std::collections::HashSet::new());
        }
        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        let limit = self.candidate_message_limit(text_match_ids);
        let sql = format!(
            "SELECT id \
             FROM messages{where_clause} \
             ORDER BY created_ts DESC \
             LIMIT {limit}"
        );
        conn.query_sync(&sql, &params)
            .map_err(|e| format!("Candidate message ID query: {e}"))
            .map(|rows| {
                rows.into_iter()
                    .filter_map(|row| {
                        row.get_named::<i64>("id")
                            .ok()
                            .or_else(|| row.get_as::<i64>(0).ok())
                    })
                    .collect()
            })
    }

    fn candidate_message_limit(
        &self,
        text_match_ids: Option<&std::collections::HashSet<i64>>,
    ) -> usize {
        if text_match_ids.is_none()
            && self.agent_filter.is_empty()
            && self.ack_filter == AckFilter::All
            && self.direction == Direction::All
            && self.sort_mode == SortMode::DateDesc
        {
            return MAX_CANDIDATE_MESSAGES_DEFAULT;
        }
        MAX_CANDIDATE_MESSAGES_FILTERED
    }

    fn request_query(&mut self) {
        self.search_dirty = true;
        self.search_debounce.clear();
    }

    fn toggle_active_filter(&mut self) {
        match self.active_filter {
            FilterSlot::Direction => self.direction = next_direction(self.direction),
            FilterSlot::Sort => self.sort_mode = next_sort(self.sort_mode),
            FilterSlot::Group => self.group_mode = next_group(self.group_mode),
            FilterSlot::Ack => self.ack_filter = next_ack(self.ack_filter),
        }
        self.request_query();
    }

    fn reset_filters(&mut self) {
        self.direction = Direction::All;
        self.sort_mode = SortMode::DateDesc;
        self.group_mode = GroupMode::None;
        self.ack_filter = AckFilter::All;
        self.agent_filter.clear();
        self.agent_project = None;
        self.cached_text_filter = None;
        self.last_synced_cursor = None;
        self.request_query();
    }
}

fn append_message_id_filter_for_column(
    column: &str,
    conditions: &mut Vec<String>,
    params: &mut Vec<Value>,
    message_ids: Option<&std::collections::HashSet<i64>>,
) -> bool {
    let Some(message_ids) = message_ids else {
        return true;
    };
    if message_ids.is_empty() {
        return false;
    }

    let mut ids: Vec<i64> = message_ids.iter().copied().collect();
    ids.sort_unstable();
    append_message_id_slice_filter_for_column(column, conditions, params, &ids)
}

fn append_message_id_slice_filter_for_column(
    column: &str,
    conditions: &mut Vec<String>,
    params: &mut Vec<Value>,
    ids: &[i64],
) -> bool {
    if ids.is_empty() {
        return false;
    }

    let first = params.len() + 1;
    let placeholders = (first..first + ids.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    conditions.push(format!("{column} IN ({placeholders})"));
    params.extend(ids.iter().copied().map(Value::BigInt));
    true
}

/// What the filters of the explorer need to know about a message.
struct CandidateMessage {
    id: i64,
    sender_id: i64,
    ack_required: bool,
    created_ts: i64,
}

/// The newest entries of `candidates`; with `statuses`, of those listed there.
fn entries_of(
    conn: &DbConn,
    mut candidates: Vec<CandidateMessage>,
    direction: Direction,
    statuses: Option<&std::collections::HashMap<i64, RecipientStatus>>,
) -> Result<Vec<DisplayEntry>, String> {
    if let Some(statuses) = statuses {
        candidates.retain(|message| statuses.contains_key(&message.id));
    }
    candidates.truncate(MAX_ENTRIES);
    let mut ids: Vec<_> = candidates.iter().map(|message| message.id).collect();
    ids.sort_unstable();
    let rows = deliveries::message_rows(
        conn,
        &ids,
        "id, subject, topic, body_md, importance, ack_required, created_ts, thread_id, \
         sender_id AS raw_sender_id, project_id AS raw_project_id",
    )?;
    let senders = deliveries::labels(conn, &keys_in(&rows, "raw_sender_id"), true)?;
    let projects = deliveries::labels(conn, &keys_in(&rows, "raw_project_id"), false)?;
    // A received copy does not show hidden recipients; the sender's does. The
    // sender's shows no receipt times: they differ between recipients.
    let outbound = direction == Direction::Outbound;
    let statuses = statuses.filter(|_| !outbound);
    let recipients = deliveries::recipient_names(conn, &ids, outbound)?;

    let unknown = RecipientStatus::default();
    let mut entries: std::collections::HashMap<_, _> = rows
        .iter()
        .filter_map(|row| {
            let id = row.get_named::<i64>("id").ok()?;
            let status = statuses
                .and_then(|statuses| statuses.get(&id))
                .unwrap_or(&unknown);
            let names = MessageNames {
                project_slug: project_label(&projects, row, "raw_project_id"),
                sender_name: agent_label(&senders, row, "raw_sender_id"),
                to_agents: recipients.get(&id).cloned().unwrap_or_default(),
            };
            Some((id, map_entry(row, direction, names, status)?))
        })
        .collect();
    Ok(candidates
        .iter()
        .filter_map(|message| entries.remove(&message.id))
        .collect())
}

/// A pressure board, and why a part of it is missing if one is.
type PressureCount = (PressureBoard, Option<String>);

/// Everything on the pressure board, through a connection of its own. What
/// cannot be read is left out, logged and named beside the board.
fn read_pressure_board(source: &crate::TerminalMailbox) -> Result<PressureCount, String> {
    fn or_empty<T>(cards: Result<Vec<T>, String>, missing: &mut Option<String>) -> Vec<T> {
        cards.unwrap_or_else(|error| {
            tracing::warn!(%error, "pressure board is incomplete");
            missing.get_or_insert(error);
            Vec::new()
        })
    }
    let db = source
        .open("explorer pressure board")?
        .ok_or_else(|| "database connection unavailable (pressure)".to_string())?;
    let conn = db.conn();
    let now = now_micros();
    let mut missing = None;
    let overdue = MailExplorerScreen::query_overdue_acks(conn, now);
    let unread = MailExplorerScreen::query_unread_hotspots(conn);
    let leases = MailExplorerScreen::query_reservation_pressure(conn, now);
    let board = PressureBoard {
        overdue_acks: or_empty(overdue, &mut missing),
        unread_hotspots: or_empty(unread, &mut missing),
        reservation_pressure: or_empty(leases, &mut missing),
        // Only a full count has a time.
        computed_at: if missing.is_none() { now } else { 0 },
    };
    Ok((board, missing))
}

/// Names of the agents and projects in `rows`, by key: joined to the counted
/// rows, both tables would be read whole.
fn pressure_labels(conn: &DbConn, rows: &[Row]) -> Result<(Labels, Labels), String> {
    Ok((
        deliveries::labels(conn, &keys_in(rows, "raw_agent_id"), true)?,
        deliveries::labels(conn, &keys_in(rows, "raw_project_id"), false)?,
    ))
}

fn count_in(row: &Row, column: &str) -> usize {
    row.get_named::<i64>(column)
        .ok()
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(0)
}

fn resolve_agent_ids_by_name(
    conn: &DbConn,
    agent_name: &str,
    project_slug: Option<&str>,
) -> Result<Option<std::collections::BTreeSet<i64>>, String> {
    if agent_name.is_empty() {
        return Ok(None);
    }
    let rows = |sql: &str, value: &str| {
        conn.query_sync(sql, &[Value::Text(value.to_string())])
            .map_err(|e| format!("Agent lookup query: {e}"))
    };
    let named: Vec<(i64, i64)> = rows(
        "SELECT id, project_id FROM agents WHERE name = ? COLLATE NOCASE",
        agent_name,
    )?
    .into_iter()
    .filter_map(|row| Some((row.get_named("id").ok()?, row.get_named("project_id").ok()?)))
    .collect();
    let every_agent = named.iter().map(|(id, _)| *id).collect();
    let Some(slug) = project_slug else {
        return Ok(Some(every_agent));
    };
    let project: Option<i64> = rows("SELECT id FROM projects WHERE slug = ?", slug)?
        .first()
        .and_then(|row| row.get_named("id").ok());
    let in_project: std::collections::BTreeSet<i64> = named
        .iter()
        .filter(|(_, id)| Some(*id) == project)
        .map(|(id, _)| *id)
        .collect();
    // Mail from another project names its sender beside the project it was sent
    // to. The name is enough if nobody else has it.
    if in_project.is_empty() && named.len() == 1 {
        return Ok(Some(every_agent));
    }
    Ok(Some(in_project))
}

impl Default for MailExplorerScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl MailScreen for MailExplorerScreen {
    #[allow(clippy::too_many_lines)]
    fn update(&mut self, event: &Event, _state: &TuiSharedState) -> Cmd<MailScreenMsg> {
        // Mouse: a click selects a row; the wheel moves the cursor (parity with j/k)
        if let Event::Mouse(mouse) = event {
            match mouse.kind {
                ftui::MouseEventKind::Down(ftui::MouseButton::Left) => {
                    if let Some(PaneAction::Select(row)) =
                        self.hits
                            .action(mouse, Some(self.cursor), self.entries.len())
                    {
                        self.cursor = row;
                        self.detail_scroll = 0;
                        self.focus = Focus::ResultList;
                        self.search_input.set_focused(false);
                    }
                }
                ftui::MouseEventKind::ScrollDown
                    if self.focus == Focus::ResultList && !self.entries.is_empty() =>
                {
                    self.cursor = (self.cursor + 1).min(self.entries.len() - 1);
                    self.detail_scroll = 0;
                }
                ftui::MouseEventKind::ScrollUp if self.focus == Focus::ResultList => {
                    self.cursor = self.cursor.saturating_sub(1);
                    self.detail_scroll = 0;
                }
                _ => {}
            }
            return Cmd::None;
        }
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            match self.focus {
                Focus::SearchBar => match key.code {
                    KeyCode::Enter => {
                        self.cached_text_filter = None;
                        self.request_query();
                        self.focus = Focus::ResultList;
                        self.search_input.set_focused(false);
                    }
                    KeyCode::Escape => {
                        self.focus = Focus::ResultList;
                        self.search_input.set_focused(false);
                    }
                    KeyCode::Tab => {
                        self.focus = Focus::FilterRail;
                        self.search_input.set_focused(false);
                    }
                    _ => {
                        let before = self.search_input.value().to_string();
                        self.search_input.handle_event(event);
                        if self.search_input.value() != before {
                            self.search_dirty = true;
                            self.search_debounce.restart();
                        }
                    }
                },

                Focus::FilterRail => match key.code {
                    KeyCode::Escape | KeyCode::Char('q') | KeyCode::Tab => {
                        self.focus = Focus::ResultList;
                    }
                    KeyCode::Char('/') => {
                        self.focus = Focus::SearchBar;
                        self.search_input.set_focused(true);
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        self.active_filter = self.active_filter.next();
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        self.active_filter = self.active_filter.prev();
                    }
                    KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right => {
                        self.toggle_active_filter();
                    }
                    KeyCode::Left => {
                        // Same as toggle for simplicity
                        self.toggle_active_filter();
                    }
                    KeyCode::Char('r') => {
                        self.reset_filters();
                    }
                    _ => {}
                },

                Focus::ResultList => match key.code {
                    KeyCode::Char('i') => {
                        self.detail_visible = !self.detail_visible;
                    }
                    KeyCode::Char('/') => {
                        self.focus = Focus::SearchBar;
                        self.search_input.set_focused(true);
                    }
                    KeyCode::Tab | KeyCode::Char('f') => {
                        self.focus = Focus::FilterRail;
                    }
                    KeyCode::Char('j') | KeyCode::Down if !self.entries.is_empty() => {
                        self.cursor = (self.cursor + 1).min(self.entries.len() - 1);
                        self.detail_scroll = 0;
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        self.cursor = self.cursor.saturating_sub(1);
                        self.detail_scroll = 0;
                    }
                    KeyCode::Char('G') | KeyCode::End if !self.entries.is_empty() => {
                        self.cursor = self.entries.len() - 1;
                        self.detail_scroll = 0;
                    }
                    KeyCode::Char('g') | KeyCode::Home => {
                        self.cursor = 0;
                        self.detail_scroll = 0;
                    }
                    KeyCode::Char('d') | KeyCode::PageDown if !self.entries.is_empty() => {
                        self.cursor = (self.cursor + 20).min(self.entries.len() - 1);
                        self.detail_scroll = 0;
                    }
                    KeyCode::Char('u') | KeyCode::PageUp => {
                        self.cursor = self.cursor.saturating_sub(20);
                        self.detail_scroll = 0;
                    }
                    KeyCode::Char('J') => {
                        let max = self.last_detail_max_scroll.get();
                        self.detail_scroll = self.detail_scroll.saturating_add(1).min(max);
                    }
                    KeyCode::Char('K') => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(1);
                    }
                    // Deep-link: Enter on result
                    KeyCode::Enter => {
                        if let Some(entry) = self.entries.get(self.cursor) {
                            return Cmd::msg(MailScreenMsg::DeepLink(DeepLinkTarget::MessageById(
                                entry.message_id,
                            )));
                        }
                    }
                    // Quick filter toggles
                    KeyCode::Char('D') => {
                        self.direction = next_direction(self.direction);
                        self.request_query();
                    }
                    KeyCode::Char('s') => {
                        self.sort_mode = next_sort(self.sort_mode);
                        self.request_query();
                    }
                    KeyCode::Char('a') => {
                        self.ack_filter = next_ack(self.ack_filter);
                        self.request_query();
                    }
                    // Toggle pressure board
                    KeyCode::Char('P') => {
                        self.pressure_mode = !self.pressure_mode;
                        if self.pressure_mode {
                            self.pressure_dirty = true;
                        }
                    }
                    // Clear all (not Ctrl+C: the shell always takes it)
                    KeyCode::Char('X') => {
                        self.search_input.clear();
                        self.reset_filters();
                    }
                    _ => {}
                },
            }
        }
        Cmd::None
    }

    fn tick(&mut self, _tick_count: u64, state: &TuiSharedState) {
        // ── Dirty-state gated data ingestion ────────────────────────
        let current_gen = state.data_generation();
        let dirty = super::dirty_since(&self.last_data_gen, &current_gen);

        if dirty.db_stats {
            self.cached_text_filter = None;
        }
        if state.terminal_mailbox().is_new_since(&self.tried_source) {
            self.search_dirty = true;
        }
        if self.search_dirty && self.search_debounce.is_ready() {
            self.execute_query(state);
        }

        if let Some((source, board)) = self.pressure_read.finish() {
            if state.terminal_mailbox().supersedes(&source) {
                self.pressure_dirty = true;
            } else {
                self.apply_pressure_board(state, board);
            }
        }
        if !state.terminal_mailbox().is_unwatched()
            && self
                .pressure_failed
                .as_ref()
                .is_some_and(|(failed, _)| failed.elapsed() >= super::FAILED_READ_PAUSE)
        {
            self.pressure_failed = None;
            self.pressure_dirty = true;
        }
        // Opening the board needs a first read even on an idle mailbox.
        if self.pressure_mode && self.pressure_dirty {
            self.refresh_pressure_board(state);
        }

        self.sync_focused_event();
        self.last_data_gen = current_gen;
    }

    fn prefers_fast_tick(&self, _state: &TuiSharedState) -> bool {
        self.pressure_read.is_running()
            || (self.search_dirty && self.search_debounce.prefers_fast_tick())
    }

    fn focused_event(&self) -> Option<&crate::tui_events::MailEvent> {
        self.focused_synthetic.as_ref()
    }

    fn view(&self, frame: &mut Frame<'_>, area: Rect, _state: &TuiSharedState) {
        self.hits.clear();
        if area.height < 4 || area.width < 30 {
            return;
        }

        // Outer bordered panel
        let outer_block = crate::tui_panel_helpers::panel_block(" Mail Explorer ");
        let inner = outer_block.inner(area);
        outer_block.render(area, frame);
        let area = inner;

        // Layout: header (3-4h) + body
        let header_h: u16 = if area.height >= 6 { 4 } else { 3 };
        let body_h = area.height.saturating_sub(header_h);

        let header_area = Rect::new(area.x, area.y, area.width, header_h);
        let body_area = Rect::new(area.x, area.y + header_h, area.width, body_h);

        render_header(
            frame,
            header_area,
            &self.search_input,
            self,
            matches!(self.focus, Focus::SearchBar),
        );

        if self.pressure_mode {
            // Pressure board takes the full body area
            render_pressure_board(
                frame,
                body_area,
                &self.pressure_board,
                self.pressure_cursor,
                matches!(self.focus, Focus::ResultList),
                self.pressure_board.computed_at == 0
                    && (self.pressure_dirty || self.pressure_read.is_running()),
                self.pressure_failed.is_some(),
            );
        } else {
            // Normal mode: filter rail (left) + results + detail (right)
            let filter_w: u16 = if area.width >= 100 { 18 } else { 14 };
            let filter_area = Rect::new(body_area.x, body_area.y, filter_w, body_area.height);

            // ResponsiveLayout controls results + detail split in the remaining space
            let remaining_area = Rect::new(
                body_area.x + filter_w,
                body_area.y,
                body_area.width.saturating_sub(filter_w),
                body_area.height,
            );

            let rl_layout = if self.detail_visible {
                ResponsiveLayout::new(Flex::vertical().constraints([Constraint::Fill]))
                    .at(
                        Breakpoint::Lg,
                        Flex::horizontal().constraints([
                            Constraint::Percentage(50.0),
                            Constraint::Percentage(50.0),
                        ]),
                    )
                    .at(
                        Breakpoint::Xl,
                        Flex::horizontal().constraints([
                            Constraint::Percentage(45.0),
                            Constraint::Percentage(55.0),
                        ]),
                    )
            } else {
                ResponsiveLayout::new(Flex::vertical().constraints([Constraint::Fill]))
            };

            let rl_split = rl_layout.split(remaining_area);
            let results_area = rl_split.rects[0];

            let filter_focused = matches!(self.focus, Focus::FilterRail);
            let results_focused = matches!(self.focus, Focus::ResultList);
            self.sync_list_state();
            render_filter_rail(frame, filter_area, self, filter_focused);
            render_results(
                frame,
                results_area,
                &self.entries,
                self.group_mode,
                &mut self.list_state.borrow_mut(),
                results_focused,
                &self.hits,
            );

            if rl_split.rects.len() >= 2 && self.detail_visible {
                render_detail(
                    frame,
                    rl_split.rects[1],
                    self.entries.get(self.cursor),
                    self.detail_scroll,
                    results_focused,
                    &self.last_detail_max_scroll,
                );
            }
        }
    }

    fn keybindings(&self) -> Vec<HelpEntry> {
        vec![
            HelpEntry {
                key: "/",
                action: "Focus search",
            },
            HelpEntry {
                key: "f / Tab",
                action: "Focus filters / back to results",
            },
            HelpEntry {
                key: "j/k",
                action: "Navigate",
            },
            HelpEntry {
                key: "Enter",
                action: "Toggle filter / Deep-link",
            },
            HelpEntry {
                key: "D",
                action: "Cycle direction",
            },
            HelpEntry {
                key: "s",
                action: "Cycle sort",
            },
            HelpEntry {
                key: "a",
                action: "Cycle ack filter",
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
                key: "X",
                action: "Clear all",
            },
            HelpEntry {
                key: "P",
                action: "Pressure board",
            },
            HelpEntry {
                key: "r",
                action: "Reset filters",
            },
            HelpEntry {
                key: "Mouse",
                action: "Click selects, wheel scrolls results",
            },
            HelpEntry {
                key: "i",
                action: "Toggle detail panel",
            },
        ]
    }

    fn context_help_tip(&self) -> Option<&'static str> {
        Some("Explore mailbox structure. Filter by agent, project, or date range.")
    }

    fn consumes_text_input(&self) -> bool {
        matches!(self.focus, Focus::SearchBar)
    }

    fn claims_key(&self, key: &ftui::KeyEvent) -> bool {
        // `/` focuses this screen's search bar rather than the global search.
        // The filter rail returns to the results with Esc, Tab, or q, so there
        // they neither arm quit, switch screens, nor quit the TUI; from the
        // result list all three stay global.
        matches!(key.code, KeyCode::Char('/'))
            || (matches!(self.focus, Focus::FilterRail)
                && matches!(
                    key.code,
                    KeyCode::Escape | KeyCode::Tab | KeyCode::Char('q')
                ))
    }

    fn copyable_content(&self) -> Option<String> {
        let entry = self.entries.get(self.cursor)?;
        if entry.body_preview.is_empty() {
            Some(entry.subject.clone())
        } else {
            Some(format!("{}\n\n{}", entry.subject, entry.body_md))
        }
    }

    fn title(&self) -> &'static str {
        "Explorer"
    }

    fn tab_label(&self) -> &'static str {
        "Explore"
    }

    fn receive_deep_link(&mut self, target: &DeepLinkTarget) -> bool {
        let (target, project) = target.scope();
        match target {
            // Every producer ("View inbox", "Fetch inbox for X") asks for the
            // agent's inbox, not everything the agent also sent.
            DeepLinkTarget::ExplorerForAgent(name) => {
                self.agent_filter.clone_from(name);
                self.agent_project = project.map(str::to_string);
                self.direction = Direction::Inbound;
                self.request_query();
                true
            }
            _ => false,
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Row mapping
// ──────────────────────────────────────────────────────────────────────

struct MessageNames {
    project_slug: String,
    sender_name: String,
    to_agents: String,
}

fn map_entry(
    row: &Row,
    direction: Direction,
    names: MessageNames,
    status: &RecipientStatus,
) -> Option<DisplayEntry> {
    let message_id: i64 = row.get_named("id").ok()?;
    let body: String = row.get_named("body_md").unwrap_or_default();
    let preview = {
        let theme = crate::tui_theme::markdown_theme();
        let rendered = crate::tui_markdown::render_body(&body, &theme);
        truncate_str(&rendered.to_plain_text(), 120)
    };

    Some(DisplayEntry {
        message_id,
        project_slug: names.project_slug,
        sender_name: names.sender_name,
        to_agents: names.to_agents,
        subject: row.get_named("subject").unwrap_or_default(),
        topic: row.get_named("topic").ok(),
        body_md: body,
        body_preview: preview,
        thread_id: row.get_named("thread_id").ok(),
        importance: row
            .get_named("importance")
            .unwrap_or_else(|_| "normal".to_string()),
        ack_required: row.get_named::<i64>("ack_required").is_ok_and(|v| v != 0),
        created_ts: row.get_named("created_ts").ok()?,
        direction,
        read_ts: status.read_ts,
        ack_ts: status.ack_ts,
    })
}

/// The later of two receipts; none while either is missing.
fn later_unless_missing(one: Option<i64>, other: Option<i64>) -> Option<i64> {
    one.zip(other).map(|(one, other)| one.max(other))
}

/// The keys in `column`, for looking up their names.
fn keys_in(rows: &[Row], column: &str) -> std::collections::BTreeSet<i64> {
    rows.iter()
        .filter_map(|row| row.get_named(column).ok())
        .collect()
}

type Labels = std::collections::HashMap<i64, String>;

fn agent_label(names: &Labels, row: &Row, id_column: &str) -> String {
    let agent_id = row.get_named::<i64>(id_column).unwrap_or(0);
    names
        .get(&agent_id)
        .cloned()
        .unwrap_or_else(|| format!("[unknown-agent-{agent_id}]"))
}

fn project_label(names: &Labels, row: &Row, id_column: &str) -> String {
    let project_id = row.get_named::<i64>(id_column).unwrap_or(0);
    names
        .get(&project_id)
        .cloned()
        .unwrap_or_else(|| format!("[unknown-project-{project_id}]"))
}

fn read_non_empty_text(row: &Row, value_column: &str) -> Option<String> {
    row.get_named::<String>(value_column)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn read_agent_label(row: &Row, value_column: &str, id_column: &str) -> String {
    let agent_id = row.get_named::<i64>(id_column).unwrap_or(0);
    read_non_empty_text(row, value_column).unwrap_or_else(|| format!("[unknown-agent-{agent_id}]"))
}

fn read_project_slug(row: &Row, value_column: &str, id_column: &str) -> String {
    let project_id = row.get_named::<i64>(id_column).unwrap_or(0);
    read_non_empty_text(row, value_column)
        .unwrap_or_else(|| format!("[unknown-project-{project_id}]"))
}

// ──────────────────────────────────────────────────────────────────────
// Sorting
// ──────────────────────────────────────────────────────────────────────

fn importance_rank(imp: &str) -> u8 {
    match imp {
        "urgent" => 4,
        "high" => 3,
        "normal" => 2,
        "low" => 1,
        _ => 0,
    }
}

fn stable_hash<T: Hash>(value: T) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Keep each group's rows together: groups in key order, rows in their sort
/// order within a group. Keys match the `mail_explorer` API's grouping.
fn group_entries(entries: &mut [DisplayEntry], mode: GroupMode) {
    let key = |entry: &DisplayEntry| match mode {
        GroupMode::None => String::new(),
        GroupMode::Project => entry.project_slug.clone(),
        GroupMode::Thread => entry
            .thread_id
            .clone()
            .unwrap_or_else(|| "(no thread)".to_string()),
        GroupMode::Agent if entry.direction == Direction::Inbound => entry.sender_name.clone(),
        GroupMode::Agent => entry.to_agents.clone(),
    };
    if mode != GroupMode::None {
        // Stable, so the sort order survives within each group.
        entries.sort_by_cached_key(key);
    }
}

fn sort_entries(entries: &mut [DisplayEntry], mode: SortMode) {
    match mode {
        SortMode::DateDesc => entries.sort_by_key(|e| std::cmp::Reverse(e.created_ts)),
        SortMode::DateAsc => entries.sort_by_key(|e| e.created_ts),
        SortMode::ImportanceDesc => {
            // Pre-compute importance ranks to avoid calling importance_rank() 2× per comparison.
            entries.sort_by_cached_key(|e| {
                (
                    std::cmp::Reverse(importance_rank(&e.importance)),
                    std::cmp::Reverse(e.created_ts),
                )
            });
        }
        SortMode::AgentAlpha => {
            entries.sort_by(|a, b| {
                let agent_a = if a.direction == Direction::Inbound {
                    &a.sender_name
                } else {
                    &a.to_agents
                };
                let agent_b = if b.direction == Direction::Inbound {
                    &b.sender_name
                } else {
                    &b.to_agents
                };
                match crate::tui_screens::cmp_ci(agent_a, agent_b) {
                    std::cmp::Ordering::Equal => b.created_ts.cmp(&a.created_ts), // reverse timestamp fallback
                    other => other,
                }
            });
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Stats
// ──────────────────────────────────────────────────────────────────────

fn compute_stats(entries: &[DisplayEntry]) -> ExplorerStats {
    use std::collections::HashSet;

    let mut projects = HashSet::new();
    let mut threads = HashSet::new();
    let mut agents = HashSet::new();
    let mut inbound = 0usize;
    let mut outbound = 0usize;
    let mut unread = 0usize;
    let mut pending_ack = 0usize;

    for e in entries {
        projects.insert(&e.project_slug);
        if let Some(ref tid) = e.thread_id {
            threads.insert(tid.as_str());
        }
        collect_agent_names(&mut agents, &e.sender_name);
        collect_agent_names(&mut agents, &e.to_agents);

        if e.direction == Direction::Inbound {
            inbound += 1;
            if e.read_ts.is_none() {
                unread += 1;
            }
            if e.ack_required && e.ack_ts.is_none() {
                pending_ack += 1;
            }
        } else {
            outbound += 1;
        }
    }

    ExplorerStats {
        inbound_count: inbound,
        outbound_count: outbound,
        unread_count: unread,
        pending_ack_count: pending_ack,
        unique_threads: threads.len(),
        unique_projects: projects.len(),
        unique_agents: agents.len(),
    }
}

fn collect_agent_names<'a>(agents: &mut std::collections::HashSet<&'a str>, names_csv: &'a str) {
    for raw in names_csv.split(',') {
        let name = raw.trim();
        if !name.is_empty()
            && mcp_agent_mail_db::project_mailbox::parse_project_mailbox_address(name).is_none()
        {
            agents.insert(name);
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Rendering
// ──────────────────────────────────────────────────────────────────────

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    input: &TextInput,
    screen: &MailExplorerScreen,
    focused: bool,
) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    let dir = direction_label(screen.direction);
    let count = screen.entries.len();
    let focus_label = if screen.focus == Focus::SearchBar {
        " [EDITING]"
    } else {
        ""
    };
    let agent_label = match (&screen.agent_project, screen.agent_filter.as_str()) {
        (_, "") => String::new(),
        (Some(project), agent) => format!("@{agent} in {project} \u{b7} "),
        (None, agent) => format!("@{agent} \u{b7} "),
    };

    let stat_line = if screen.pressure_mode {
        let pb = &screen.pressure_board;
        let age = if pb.computed_at > 0 {
            let iso = micros_to_iso(pb.computed_at);
            if iso.len() >= 19 {
                iso[11..19].to_string()
            } else {
                iso
            }
        } else {
            "---".to_string()
        };
        format!(
            "PRESSURE: ack:{} unread:{} reserv:{} @{age} | P:toggle",
            pb.overdue_acks.len(),
            pb.unread_hotspots.len(),
            pb.reservation_pressure.len(),
        )
    } else {
        let stats = &screen.stats;
        format!(
            "{agent_label}in:{} out:{} unread:{} ack:{} thr:{} proj:{}",
            stats.inbound_count,
            stats.outbound_count,
            stats.unread_count,
            stats.pending_ack_count,
            stats.unique_threads,
            stats.unique_projects,
        )
    };

    let mode_label = if screen.pressure_mode {
        " [PRESSURE]"
    } else {
        ""
    };
    let title = format!("Explorer {dir} ({count}){focus_label}{mode_label}");
    let block = Block::default()
        .title(&title)
        .borders(super::title_line(area))
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let input_area = Rect::new(inner.x, inner.y, inner.width, 1);
    input.render(input_area, frame);

    if inner.height >= 2 {
        let w = inner.width as usize;
        let error = if screen.pressure_mode {
            screen.pressure_failed.as_ref().map(|(_, error)| error)
        } else {
            screen.last_error.as_ref()
        };
        let (hint, style) = if screen.db_context_unavailable {
            (
                truncate_str(
                    "Database context unavailable. Check DB URL/project scope and refresh.",
                    w,
                ),
                crate::tui_theme::text_error(&tp),
            )
        } else if let Some(err) = error {
            (
                truncate_str(&format!("ERR: {err}"), w),
                crate::tui_theme::text_error(&tp),
            )
        } else {
            (
                truncate_str(&stat_line, w),
                crate::tui_theme::text_meta(&tp),
            )
        };

        let hint_area = Rect::new(inner.x, inner.y + 1, inner.width, 1);
        Paragraph::new(hint).style(style).render(hint_area, frame);
    }
}

fn render_filter_rail(
    frame: &mut Frame<'_>,
    area: Rect,
    screen: &MailExplorerScreen,
    focused: bool,
) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = Block::default()
        .title("Filters")
        .borders(super::title_line(area))
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let in_rail = screen.focus == Focus::FilterRail;
    let w = inner.width as usize;

    let filters: &[(FilterSlot, &str, &str)] = &[
        (
            FilterSlot::Direction,
            "Dir",
            direction_label(screen.direction),
        ),
        (FilterSlot::Sort, "Sort", sort_label(screen.sort_mode)),
        (FilterSlot::Group, "Group", group_label(screen.group_mode)),
        (FilterSlot::Ack, "Ack", ack_label(screen.ack_filter)),
    ];

    for (i, &(slot, label, value)) in filters.iter().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let y = inner.y + (i as u16) * 2;
        if y >= inner.y + inner.height {
            break;
        }

        let is_active = in_rail && screen.active_filter == slot;
        let marker = if is_active { '>' } else { ' ' };

        let label_style = if is_active {
            crate::tui_theme::text_facet_active(&tp)
        } else {
            crate::tui_theme::text_meta(&tp)
        };

        let label_text = format!("{marker} {label}");
        let label_line = truncate_str(&label_text, w);
        let label_area = Rect::new(inner.x, y, inner.width, 1);
        Paragraph::new(label_line)
            .style(label_style)
            .render(label_area, frame);

        let value_y = y + 1;
        if value_y < inner.y + inner.height {
            let val_text = format!("  [{value}]");
            let val_line = truncate_str(&val_text, w);
            let val_area = Rect::new(inner.x, value_y, inner.width, 1);
            let val_style = if is_active {
                Style::default().fg(tp.selection_indicator)
            } else {
                Style::default()
            };
            Paragraph::new(val_line)
                .style(val_style)
                .render(val_area, frame);
        }
    }

    // Help hint
    let help_y = inner.y + inner.height - 1;
    if help_y > inner.y + 9 {
        let hint = if in_rail {
            "Enter:toggle r:reset"
        } else {
            "f:filters"
        };
        let hint_area = Rect::new(inner.x, help_y, inner.width, 1);
        Paragraph::new(truncate_str(hint, w))
            .style(crate::tui_theme::text_hint(&tp))
            .render(hint_area, frame);
    }
}

fn render_results(
    frame: &mut Frame<'_>,
    area: Rect,
    entries: &[DisplayEntry],
    group_mode: GroupMode,
    list_state: &mut VirtualizedListState,
    focused: bool,
    hits: &crate::tui_hit_regions::PaneHits,
) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = match group_mode {
        GroupMode::None => "Messages".to_string(),
        grouped => format!("Messages · grouped by {}", group_label(grouped)),
    };
    let block = Block::default()
        .title(&title)
        .borders(super::title_line(area))
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    if entries.is_empty() {
        Paragraph::new("  No messages found.").render(inner, frame);
        return;
    }

    // Build rows for VirtualizedList
    let rows: Vec<ExplorerDisplayRow> = entries
        .iter()
        .map(|entry| ExplorerDisplayRow {
            entry: entry.clone(),
        })
        .collect();

    VirtualizedList::new(&rows)
        .show_scrollbar(true)
        .render(inner, frame, list_state);
    // The widget settles the first visible row while it draws.
    hits.rows(inner, list_state.scroll_offset(), 1);
}

#[allow(clippy::cast_possible_truncation)]
fn render_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    entry: Option<&DisplayEntry>,
    scroll: usize,
    focused: bool,
    max_scroll_cell: &std::cell::Cell<usize>,
) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = Block::default()
        .title("Detail")
        .borders(super::title_line(area))
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        max_scroll_cell.set(0);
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

    let Some(entry) = entry else {
        max_scroll_cell.set(0);
        Paragraph::new("Select a message to view details.").render(content_inner, frame);
        return;
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let dir = match entry.direction {
        Direction::Inbound => "Inbound",
        Direction::Outbound => "Outbound",
        Direction::All => "Unknown",
    };
    lines.push(Line::raw(format!("Dir:     {dir}")));
    lines.push(Line::raw(format!("Subject: {}", entry.subject)));
    if let Some(topic) = entry.topic.as_deref() {
        lines.push(Line::raw(format!("Topic:   {topic}")));
    }
    lines.push(Line::raw(format!("From:    {}", entry.sender_name)));
    lines.push(Line::raw(format!("To:      {}", entry.to_agents)));
    lines.push(Line::raw(format!("Project: {}", entry.project_slug)));
    if let Some(ref tid) = entry.thread_id {
        lines.push(Line::raw(format!("Thread:  {tid}")));
    }
    lines.push(Line::raw(format!("Import.: {}", entry.importance)));
    if entry.ack_required {
        let ack_status = if entry.ack_ts.is_some() {
            "acknowledged"
        } else {
            "pending"
        };
        lines.push(Line::raw(format!("Ack:     {ack_status}")));
    }
    lines.push(Line::raw(format!(
        "Time:    {}",
        micros_to_iso(entry.created_ts)
    )));
    lines.push(Line::raw(String::new()));
    lines.push(Line::raw("--- Body ---"));

    let body_hash = stable_hash(entry.body_md.as_bytes());
    let theme_key = crate::tui_theme::current_theme_env_value();
    DETAIL_BODY_CACHE.with(|cache_cell| {
        let mut cache = cache_cell.borrow_mut();
        let is_miss = cache.as_ref().is_none_or(|cached| {
            cached.message_id != entry.message_id
                || cached.body_hash != body_hash
                || cached.theme_key != theme_key
        });
        if is_miss {
            let md_theme = crate::tui_theme::markdown_theme();
            let rendered = crate::tui_markdown::render_body(&entry.body_md, &md_theme);
            *cache = Some(DetailBodyCache {
                message_id: entry.message_id,
                body_hash,
                theme_key,
                rendered,
            });
        }
        if let Some(cached) = cache.as_ref() {
            for line in cached.rendered.lines() {
                lines.push(line.clone());
            }
        }
    });

    let visible_height = usize::from(content_inner.height).max(1);
    // Use a generous max_scroll to ensure all wrapped content is reachable.
    // The exact wrapped line count is hard to compute without rendering, so
    // we use 3x the logical line count as an upper bound (most lines wrap
    // to at most 3 visual lines at typical terminal widths).
    let max_scroll = (lines.len().saturating_mul(3)).saturating_sub(visible_height);
    max_scroll_cell.set(max_scroll);
    let clamped_scroll = scroll.min(max_scroll);
    Paragraph::new(Text::from_lines(lines))
        .wrap(ftui::text::WrapMode::Word)
        .scroll((clamped_scroll as u16, 0))
        .render(content_inner, frame);
}

// ──────────────────────────────────────────────────────────────────────
// Pressure board rendering
// ──────────────────────────────────────────────────────────────────────

#[allow(clippy::cast_possible_truncation, clippy::too_many_lines)]
fn render_pressure_board(
    frame: &mut Frame<'_>,
    area: Rect,
    board: &PressureBoard,
    cursor: usize,
    focused: bool,
    loading: bool,
    failed: bool,
) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = Block::default()
        .title("Pressure Board")
        .borders(super::title_line(area))
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    if board.is_empty() {
        let (text, color) = if loading {
            (
                "  Counting overdue, unread and reserved work...",
                tp.text_muted,
            )
        } else if failed {
            (
                "  Overdue, unread and reserved work could not be counted.",
                tp.severity_warn,
            )
        } else {
            ("  No pressure signals. All clear.", tp.severity_ok)
        };
        Paragraph::new(text)
            .style(Style::default().fg(color))
            .render(inner, frame);
        return;
    }

    let w = inner.width as usize;

    // Build all lines with their styles
    let mut lines: Vec<(String, Style)> = Vec::new();
    let mut card_line_indices: Vec<usize> = Vec::new();
    let mut card_index: usize = 0;

    // Section: Overdue Acks
    if !board.overdue_acks.is_empty() {
        lines.push((
            format!(
                "\u{26A0} Overdue Acks ({} agent/project groups)",
                board.overdue_acks.len()
            ),
            Style::default().fg(tp.metric_messages),
        ));

        for card in &board.overdue_acks {
            let marker = if card_index == cursor { '>' } else { ' ' };
            let oldest_time = {
                let iso = micros_to_iso(card.oldest_ts);
                if iso.len() >= 19 {
                    iso[11..19].to_string()
                } else {
                    iso
                }
            };
            let line = format!(
                "{marker} {:<16} {:<20} {:>3} overdue  {}m ago (since {oldest_time})",
                truncate_str(&card.agent_name, 16),
                super::end_of_name(&card.project_slug, 20),
                card.count,
                card.age_minutes,
            );
            card_line_indices.push(lines.len());
            lines.push((
                truncate_str(&line, w),
                if card_index == cursor {
                    Style::default().fg(tp.selection_indicator)
                } else {
                    Style::default().fg(tp.severity_error)
                },
            ));
            card_index += 1;
        }
        lines.push((String::new(), Style::default()));
    }

    // Section: Unread Hotspots
    if !board.unread_hotspots.is_empty() {
        lines.push((
            format!(
                "\u{1F4EC} Unread Concentrations ({} agent/project groups)",
                board.unread_hotspots.len()
            ),
            Style::default().fg(tp.metric_messages),
        ));

        for card in &board.unread_hotspots {
            let marker = if card_index == cursor { '>' } else { ' ' };
            let pct = (card.unread_count * 100)
                .checked_div(card.total_inbound)
                .unwrap_or(0);
            let line = format!(
                "{marker} {:<16} {:<20} {:>3} unread / {} total ({}%)",
                truncate_str(&card.agent_name, 16),
                super::end_of_name(&card.project_slug, 20),
                card.unread_count,
                card.total_inbound,
                pct,
            );
            card_line_indices.push(lines.len());
            lines.push((
                truncate_str(&line, w),
                if card_index == cursor {
                    Style::default().fg(tp.selection_indicator)
                } else {
                    Style::default().fg(tp.severity_warn)
                },
            ));
            card_index += 1;
        }
        lines.push((String::new(), Style::default()));
    }

    // Section: Reservation Pressure
    if !board.reservation_pressure.is_empty() {
        lines.push((
            format!(
                "\u{1F512} Reservation Pressure ({} active)",
                board.reservation_pressure.len()
            ),
            Style::default().fg(tp.metric_messages),
        ));

        for card in &board.reservation_pressure {
            let marker = if card_index == cursor { '>' } else { ' ' };
            let excl = if card.exclusive { "excl" } else { "share" };
            let urgency = if card.ttl_remaining_minutes <= 10 {
                "!!"
            } else if card.ttl_remaining_minutes <= 30 {
                "! "
            } else {
                "  "
            };
            let line = format!(
                "{marker}{urgency}{:<16} {:<20} {excl} {:>4}m  {}",
                truncate_str(&card.agent_name, 16),
                super::end_of_name(&card.project_slug, 20),
                card.ttl_remaining_minutes,
                truncate_str(&card.path_pattern, 30),
            );
            card_line_indices.push(lines.len());
            let style = if card_index == cursor {
                Style::default().fg(tp.selection_indicator)
            } else if card.ttl_remaining_minutes <= 10 {
                Style::default().fg(tp.severity_error)
            } else {
                Style::default().fg(tp.metric_requests)
            };
            lines.push((truncate_str(&line, w), style));
            card_index += 1;
        }
    }

    // Render visible lines
    let visible_h = inner.height as usize;

    // Find the cursor card's line index for scrolling
    let cursor_line = card_line_indices.get(cursor).copied().unwrap_or(0);
    let (start, end) = viewport_range(lines.len(), visible_h, cursor_line);
    let viewport = &lines[start..end];

    for (i, (text, style)) in viewport.iter().enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.y + inner.height {
            break;
        }
        let line_area = Rect::new(inner.x, y, inner.width, 1);
        Paragraph::new(text.clone())
            .style(*style)
            .render(line_area, frame);
    }
}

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

fn truncate_str(s: &str, max_chars: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= max_chars {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        t.push('\u{2026}');
        t
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use ftui::Modifiers;
    use ftui_harness::buffer_to_text;
    use std::collections::HashSet;

    #[test]
    fn the_pressure_board_of_a_watched_mailbox_is_counted_beside_the_drawing_thread() {
        fn cards(board: &PressureBoard) -> Vec<String> {
            let overdue = board.overdue_acks.iter().map(|card| {
                format!(
                    "overdue {} {} {} {}",
                    card.agent_name, card.project_slug, card.count, card.oldest_ts
                )
            });
            let unread = board.unread_hotspots.iter().map(|card| {
                format!(
                    "unread {} {} {}/{}",
                    card.agent_name, card.project_slug, card.unread_count, card.total_inbound
                )
            });
            let leases = board.reservation_pressure.iter().map(|card| {
                format!(
                    "lease {} {} {} {}",
                    card.agent_name, card.project_slug, card.path_pattern, card.exclusive
                )
            });
            overdue.chain(unread).chain(leases).collect()
        }
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        let mut direct = MailExplorerScreen::new();
        direct.pressure_mode = true;
        direct.tick(0, &mailbox.unwatched());
        let expected = cards(&direct.pressure_board);
        assert_eq!(expected[0], "overdue RedStone station 1 1700000120000000");
        assert!(expected.contains(&"unread RedStone station 1/1".to_string()));
        assert!(expected.contains(&"lease BlueLake harbour src/*.rs true".to_string()));

        let mut screen = MailExplorerScreen::new();
        screen.pressure_mode = true;
        // Counted before the poller opened the mailbox anew.
        let earlier = mailbox.state.terminal_mailbox();
        assert!(screen.pressure_read.start("stale", earlier, |_| {
            let board = PressureBoard {
                overdue_acks: vec![AckPressureCard {
                    agent_name: "Stale".to_string(),
                    project_slug: "stale".to_string(),
                    count: 9,
                    oldest_ts: 1,
                    age_minutes: 1,
                }],
                ..PressureBoard::default()
            };
            Ok((board, None))
        }));
        mailbox.publish();
        screen.tick(0, &mailbox.state);
        assert!(screen.pressure_read.is_running());
        assert!(screen.pressure_board.is_empty());
        mailbox.tick_until(&mut screen, "the pressure board", |screen| {
            !screen.pressure_board.is_empty()
        });
        assert_eq!(cards(&screen.pressure_board), expected);
    }

    #[test]
    fn what_could_not_be_read_is_read_again_on_a_quiet_mailbox() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        mailbox.take_away();
        let mut screen = MailExplorerScreen::new();
        screen.pressure_mode = true;
        screen.tick(0, &mailbox.state);
        assert!(screen.db_context_unavailable);
        assert!(screen.search_dirty);
        assert!(!screen.search_debounce.is_ready());
        mailbox.tick_until(&mut screen, "the failed count", |screen| {
            screen.pressure_failed.is_some()
        });
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 40, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 40), &mailbox.state);
        let text = buffer_to_text(&frame.buffer);
        assert!(text.contains("could not be counted"), "{text}");
        assert!(!text.contains("All clear"), "{text}");

        // The poller has nothing new to tell; only the pause is over.
        mailbox.bring_back();
        screen.search_debounce.clear();
        screen.pressure_failed = Instant::now()
            .checked_sub(crate::tui_screens::FAILED_READ_PAUSE)
            .map(|failed| (failed, "earlier".to_string()));
        assert!(screen.pressure_failed.is_some());
        mailbox.tick_until(&mut screen, "the messages and the board", |screen| {
            !screen.entries.is_empty() && !screen.pressure_board.is_empty()
        });
        assert!(!screen.db_context_unavailable);
        assert!(!screen.search_dirty);
        assert!(screen.pressure_failed.is_none());
    }

    #[test]
    fn a_read_refused_by_a_busy_database_is_repeated_and_a_broken_one_is_not() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        for (error, repeated) in [
            (
                "Explorer recipient snapshot: Query error: database is busy (recovery in progress)",
                true,
            ),
            ("Query error: no such column: subject", false),
        ] {
            let mut screen = MailExplorerScreen::new();
            screen.search_dirty = false;
            let signature = screen.current_query_signature();
            screen.entries_failed(&mailbox.state, &signature, error.to_string());
            assert_eq!(screen.search_dirty, repeated, "{error}");
            assert_eq!(screen.last_error.as_deref(), Some(error));
            assert!(!screen.prefers_fast_tick(&mailbox.state), "{error}");
        }
    }

    #[test]
    fn a_count_that_failed_leaves_the_last_full_board_standing() {
        let state = TuiSharedState::new(&broken_db_config());
        let mut screen = MailExplorerScreen::new();
        screen.pressure_mode = true;
        let full = PressureBoard {
            overdue_acks: vec![test_ack_card("RedFox", 5, 90)],
            computed_at: 1_700_000_000_000_000,
            ..PressureBoard::default()
        };
        screen.apply_pressure_board(&state, Ok((full, None)));
        assert!(screen.pressure_failed.is_none());

        let refused = Some("database is busy".to_string());
        screen.apply_pressure_board(&state, Ok((PressureBoard::default(), refused)));
        assert_eq!(screen.pressure_board.overdue_acks.len(), 1);
        assert!(screen.pressure_failed.is_some());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 40, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 40), &state);
        let text = buffer_to_text(&frame.buffer);
        assert!(text.contains("ERR: database is busy"), "{text}");
        assert!(text.contains("RedFox"), "{text}");
    }

    #[test]
    fn screen_defaults() {
        let screen = MailExplorerScreen::new();
        assert_eq!(screen.focus, Focus::ResultList);
        assert_eq!(screen.direction, Direction::All);
        assert_eq!(screen.sort_mode, SortMode::DateDesc);
        assert_eq!(screen.group_mode, GroupMode::None);
        assert_eq!(screen.ack_filter, AckFilter::All);
        assert!(screen.entries.is_empty());
        assert!(screen.search_dirty);
        assert_eq!(screen.agent_filter, "");
    }

    #[test]
    fn typed_explorer_search_coalesces_edits_until_elapsed_and_returns_to_idle() {
        use std::time::{Duration, Instant};
        let state = TuiSharedState::new(&broken_db_config());
        let mut screen = MailExplorerScreen::new();
        screen.search_dirty = false;
        assert!(!screen.prefers_fast_tick(&state));

        for ch in ['/', 'a'] {
            screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char(ch))), &state);
        }
        assert!(screen.prefers_fast_tick(&state));
        screen.search_debounce.deadline = Some(Instant::now() + Duration::from_secs(60));
        for tick in 1..=10 {
            screen.tick(tick, &state);
        }
        assert_eq!(state.screen_diagnostics_since(0), []);

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('b'))), &state);
        assert_eq!(screen.search_input.value(), "ab");
        assert!(screen.prefers_fast_tick(&state));
        screen.search_debounce.deadline = Some(Instant::now());
        screen.tick(11, &state);
        assert!(screen.db_context_unavailable);
        assert!(!screen.prefers_fast_tick(&state));
        for tick in 12..=32 {
            screen.tick(tick, &state);
        }
        assert_eq!(state.screen_diagnostics_since(0).len(), 1);

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('c'))), &state);
        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Enter)), &state);
        assert!(screen.search_debounce.is_ready());
        assert!(screen.prefers_fast_tick(&state));
        screen.tick(33, &state);
        assert_eq!(state.screen_diagnostics_since(0).len(), 2);
        assert!(!screen.prefers_fast_tick(&state));
    }

    #[test]
    fn explorer_text_search_reads_the_displayed_archive_and_rebinds_on_mailbox_change() {
        let dir = tempfile::tempdir().unwrap();
        let config = mcp_agent_mail_core::Config {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                &dir.path().join("missing.sqlite3"),
            ),
            storage_root: dir.path().join("archive"),
            ..Default::default()
        };
        let project = config.storage_root.join("projects/alpha");
        let messages = project.join("messages/2026/04");
        std::fs::create_dir_all(&messages).unwrap();
        std::fs::write(
            project.join("project.json"),
            r#"{"slug":"alpha","human_key":"/alpha","created_at":0}"#,
        )
        .unwrap();
        for (id, subject) in [(1, "orchard"), (2, "meadow")] {
            let header = serde_json::json!({
                "id": id, "from": "BlueLake", "to": ["RedFox"], "subject": subject,
                "importance": "normal", "created_ts": "2026-04-01T12:00:00Z"
            });
            std::fs::write(
                messages.join(format!("2026-04-01T12-00-00Z__{subject}__{id}.md")),
                format!("---json\n{header}\n---\n\n{subject}\n"),
            )
            .unwrap();
        }
        let state = TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();
        screen.direction = Direction::Outbound;
        screen.search_input.set_value("orchard");
        screen.tick(1, &state);
        assert_eq!(screen.last_error, None);
        assert_eq!(screen.entries.len(), 1);
        assert_eq!(screen.entries[0].subject, "orchard");
        assert!(screen.focused_event().is_some());
        assert!(!dir.path().join("missing.sqlite3").exists());
        assert!(!config.storage_root.join("search_index").exists());

        screen.search_input.set_value("absenttoken");
        screen.request_query();
        screen.tick(2, &state);
        assert_eq!(screen.last_error, None);
        assert!(screen.entries.is_empty());
        assert!(screen.focused_event().is_none());

        screen.search_input.set_value("meadow");
        screen.request_query();
        screen.tick(3, &state);
        assert_eq!(screen.entries.len(), 1);
        assert_eq!(screen.entries[0].subject, "meadow");
        let mut other = state.config_snapshot();
        other.storage_root = dir.path().join("elsewhere").display().to_string();
        state.update_config_snapshot(other);
        screen.request_query();
        screen.tick(4, &state);
        assert!(screen.db_context_unavailable);
        assert!(screen.cached_text_filter.is_none());
        assert!(screen.entries.is_empty());
        assert_eq!(screen.stats.outbound_count, 0);
        assert!(screen.focused_event().is_none());
    }

    #[test]
    fn explorer_query_error_only_preserves_results_for_the_same_filters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("incomplete.sqlite3");
        let conn = DbConn::open_file(path.to_str().unwrap()).unwrap();
        conn.execute_raw("CREATE TABLE messages (id INTEGER PRIMARY KEY)")
            .unwrap();
        drop(conn);
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&path),
            storage_root: dir.path().to_path_buf(),
            ..Default::default()
        });
        let mut screen = MailExplorerScreen::new();
        screen.entries = vec![test_entry(42, 100, Direction::Outbound)];
        screen.last_loaded_query_signature = Some(screen.current_query_signature());
        screen.tick(1, &state);
        assert!(!screen.db_context_unavailable);
        assert!(screen.last_error.is_some());
        assert_eq!(screen.entries.len(), 1);
        assert!(screen.focused_event().is_some());

        screen.receive_deep_link(&DeepLinkTarget::ExplorerForAgent("BlueLake".to_string()));
        screen.tick(2, &state);
        assert!(screen.last_error.is_some());
        assert!(screen.entries.is_empty());
        assert!(screen.focused_event().is_none());
        assert!(!screen.prefers_fast_tick(&state));
    }

    #[test]
    fn recent_candidate_message_ids_limits_to_recent_rows() {
        let conn = DbConn::open_memory().expect("open memory db");
        conn.execute_raw(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                created_ts INTEGER NOT NULL
            )",
        )
        .expect("create messages");
        let values = (1..=MAX_CANDIDATE_MESSAGES_DEFAULT + 3)
            .map(|id| format!("({id}, {id})"))
            .collect::<Vec<_>>()
            .join(", ");
        conn.execute_raw(&format!(
            "INSERT INTO messages (id, created_ts) VALUES {values}"
        ))
        .expect("seed messages");

        let screen = MailExplorerScreen::new();
        let ids = screen
            .recent_candidate_message_ids(&conn, None)
            .expect("candidate query");

        assert_eq!(ids.len(), MAX_CANDIDATE_MESSAGES_DEFAULT);
        assert!(
            !ids.contains(&1),
            "oldest row should fall outside candidate window"
        );
        let newest_id = i64::try_from(MAX_CANDIDATE_MESSAGES_DEFAULT)
            .unwrap_or(i64::MAX)
            .saturating_add(3);
        assert!(ids.contains(&newest_id));
    }

    #[test]
    fn recent_candidate_message_ids_respects_text_filter_subset() {
        let conn = DbConn::open_memory().expect("open memory db");
        conn.execute_raw(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                created_ts INTEGER NOT NULL
            )",
        )
        .expect("create messages");
        conn.execute_raw("INSERT INTO messages (id, created_ts) VALUES (1, 10), (2, 20), (3, 30)")
            .expect("seed messages");

        let filter_ids = HashSet::from([1_i64, 3_i64]);
        let screen = MailExplorerScreen::new();
        let ids = screen
            .recent_candidate_message_ids(&conn, Some(&filter_ids))
            .expect("candidate query");

        assert_eq!(ids, filter_ids);
    }

    fn create_explorer_query_schema(conn: &DbConn) {
        conn.execute_raw(
            "CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                slug TEXT NOT NULL
            )",
        )
        .expect("create projects");
        conn.execute_raw(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                project_id INTEGER NOT NULL DEFAULT 1,
                name TEXT NOT NULL
            )",
        )
        .expect("create agents");
        conn.execute_raw(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                project_id INTEGER NOT NULL,
                sender_id INTEGER NOT NULL,
                subject TEXT NOT NULL,
                topic TEXT,
                body_md TEXT NOT NULL,
                importance TEXT NOT NULL,
                ack_required INTEGER NOT NULL,
                created_ts INTEGER NOT NULL,
                thread_id TEXT
            )",
        )
        .expect("create messages");
        conn.execute_raw(
            "CREATE TABLE message_recipients (
                message_id INTEGER NOT NULL,
                agent_id INTEGER NOT NULL,
                kind TEXT NOT NULL DEFAULT 'to',
                read_ts INTEGER,
                ack_ts INTEGER,
                PRIMARY KEY(message_id, agent_id)
            )",
        )
        .expect("create recipients");
        conn.execute_raw(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER NOT NULL,
                agent_id INTEGER NOT NULL,
                path_pattern TEXT,
                \"exclusive\" INTEGER NOT NULL,
                expires_ts INTEGER NOT NULL,
                released_ts INTEGER
            )",
        )
        .expect("create reservations");
        conn.execute_raw(
            "CREATE TABLE file_reservation_releases (
                reservation_id INTEGER NOT NULL
            )",
        )
        .expect("create reservation release ledger");
    }

    #[test]
    fn fetch_inbound_populates_recipients_and_pending_status_from_batched_queries() {
        let conn = DbConn::open_memory().expect("open memory db");
        create_explorer_query_schema(&conn);
        conn.execute_raw(
            "INSERT INTO projects (id, slug) VALUES (1, 'alpha');
             INSERT INTO agents (id, name) VALUES
                (1, 'Sender'),
                (2, 'BlueLake'),
                (3, 'RedFox');
             INSERT INTO messages
                (id, project_id, sender_id, subject, topic, body_md, importance, ack_required, created_ts, thread_id)
             VALUES
                (10, 1, 1, 'Deploy notice', 'release.v31', 'Ship it', 'high', 1, 1000, 'br-10');
             INSERT INTO message_recipients (message_id, agent_id, read_ts, ack_ts) VALUES
                (10, 2, 1200, 1300),
                (10, 3, NULL, NULL);",
        )
        .expect("seed inbound rows");

        let screen = MailExplorerScreen::new();
        let entries = screen.fetch_inbound(&conn, None).expect("fetch inbound");

        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.message_id, 10);
        assert_eq!(entry.topic.as_deref(), Some("release.v31"));
        assert!(entry.to_agents.contains("BlueLake"));
        assert!(entry.to_agents.contains("RedFox"));
        assert_eq!(
            entry.read_ts, None,
            "any unread recipient should keep badge pending"
        );
        assert_eq!(
            entry.ack_ts, None,
            "any unacked recipient should keep ack pending"
        );
    }

    #[test]
    fn recipient_names_by_message_orders_delivery_kinds_semantically() {
        let conn = DbConn::open_memory().expect("open memory db");
        create_explorer_query_schema(&conn);
        conn.execute_raw(
            "INSERT INTO agents (id, name) VALUES
                (1, 'BccAgent'),
                (2, 'CcAgent'),
                (3, 'ToAgent');
             INSERT INTO message_recipients (message_id, agent_id, kind) VALUES
                (10, 1, 'bcc'),
                (10, 2, 'cc'),
                (10, 3, 'to');",
        )
        .expect("seed recipient kinds");

        let names = deliveries::recipient_names(&conn, &[10], true).expect("recipient lookup");

        assert_eq!(
            names.get(&10).map(String::as_str),
            Some("ToAgent, CcAgent, BccAgent")
        );
    }

    #[test]
    fn fetch_inbound_acknowledged_filter_uses_matching_recipient_subset_for_status() {
        let conn = DbConn::open_memory().expect("open memory db");
        create_explorer_query_schema(&conn);
        conn.execute_raw(
            "INSERT INTO projects (id, slug) VALUES (1, 'alpha');
             INSERT INTO agents (id, name) VALUES
                (1, 'Sender'),
                (2, 'BlueLake'),
                (3, 'RedFox');
             INSERT INTO messages
                (id, project_id, sender_id, subject, body_md, importance, ack_required, created_ts, thread_id)
             VALUES
                (10, 1, 1, 'Deploy notice', 'Ship it', 'high', 1, 1000, 'br-10');
             INSERT INTO message_recipients (message_id, agent_id, read_ts, ack_ts) VALUES
                (10, 2, 1200, 1300),
                (10, 3, NULL, NULL);",
        )
        .expect("seed inbound rows");

        let mut screen = MailExplorerScreen::new();
        screen.ack_filter = AckFilter::Acknowledged;
        let entries = screen.fetch_inbound(&conn, None).expect("fetch inbound");

        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.message_id, 10);
        assert_eq!(entry.ack_ts, Some(1300));
        assert_eq!(entry.read_ts, Some(1200));
    }

    #[test]
    fn fetch_outbound_populates_recipients_without_grouped_join() {
        let conn = DbConn::open_memory().expect("open memory db");
        create_explorer_query_schema(&conn);
        conn.execute_raw(
            "INSERT INTO projects (id, slug) VALUES (1, 'alpha');
             INSERT INTO agents (id, name) VALUES
                (1, 'Sender'),
                (2, 'BlueLake'),
                (3, 'RedFox');
             INSERT INTO messages
                (id, project_id, sender_id, subject, body_md, importance, ack_required, created_ts, thread_id)
             VALUES
                (10, 1, 1, 'Deploy notice', 'Ship it', 'high', 1, 1000, 'br-10');
             INSERT INTO message_recipients (message_id, agent_id, read_ts, ack_ts) VALUES
                (10, 2, 1200, 1300),
                (10, 3, NULL, NULL);",
        )
        .expect("seed outbound rows");

        let mut screen = MailExplorerScreen::new();
        screen.agent_filter = "Sender".to_string();
        let entries = screen.fetch_outbound(&conn, None).expect("fetch outbound");

        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.message_id, 10);
        assert!(entry.to_agents.contains("BlueLake"));
        assert!(entry.to_agents.contains("RedFox"));
        assert_eq!(entry.read_ts, None);
        assert_eq!(entry.ack_ts, None);
    }

    #[test]
    fn fetch_inbound_keeps_rows_with_missing_sender_project_and_recipient_joins() {
        let conn = DbConn::open_memory().expect("open memory db");
        create_explorer_query_schema(&conn);
        conn.execute_raw(
            "INSERT INTO agents (id, name) VALUES (2, 'BlueLake');
             INSERT INTO messages
                (id, project_id, sender_id, subject, body_md, importance, ack_required, created_ts, thread_id)
             VALUES
                (10, 1, 1, 'Deploy notice', 'Ship it', 'high', 1, 1000, 'br-10');
             INSERT INTO message_recipients (message_id, agent_id, read_ts, ack_ts) VALUES
                (10, 2, NULL, NULL),
                (10, 99, NULL, NULL);",
        )
        .expect("seed inbound rows");

        let screen = MailExplorerScreen::new();
        let entries = screen.fetch_inbound(&conn, None).expect("fetch inbound");

        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.sender_name, "[unknown-agent-1]");
        assert_eq!(entry.project_slug, "[unknown-project-1]");
        assert!(entry.to_agents.contains("BlueLake"));
        assert!(entry.to_agents.contains("[unknown-agent-99]"));
    }

    #[test]
    fn fetch_outbound_keeps_rows_with_missing_sender_or_project_join() {
        let conn = DbConn::open_memory().expect("open memory db");
        create_explorer_query_schema(&conn);
        conn.execute_raw(
            "INSERT INTO agents (id, name) VALUES (2, 'BlueLake');
             INSERT INTO messages
                (id, project_id, sender_id, subject, body_md, importance, ack_required, created_ts, thread_id)
             VALUES
                (10, 1, 1, 'Deploy notice', 'Ship it', 'high', 1, 1000, 'br-10');
             INSERT INTO message_recipients (message_id, agent_id, read_ts, ack_ts) VALUES
                (10, 2, NULL, NULL);",
        )
        .expect("seed outbound rows");

        let screen = MailExplorerScreen::new();
        let entries = screen.fetch_outbound(&conn, None).expect("fetch outbound");

        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.sender_name, "[unknown-agent-1]");
        assert_eq!(entry.project_slug, "[unknown-project-1]");
        assert!(entry.to_agents.contains("BlueLake"));
    }

    #[test]
    fn pressure_queries_keep_rows_with_missing_agent_or_project_joins() {
        let conn = DbConn::open_memory().expect("open memory db");
        create_explorer_query_schema(&conn);
        conn.execute_raw(
            "INSERT INTO messages
                (id, project_id, sender_id, subject, body_md, importance, ack_required, created_ts, thread_id)
             VALUES
                (10, 1, 7, 'Deploy notice', 'Ship it', 'high', 1, 1000, 'br-10');
             INSERT INTO message_recipients (message_id, agent_id, read_ts, ack_ts) VALUES
                (10, 99, NULL, NULL);
             INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, \"exclusive\", expires_ts, released_ts)
             VALUES
                (1, 1, 77, 'src/**', 1, 5000000000, NULL);",
        )
        .expect("seed pressure rows");

        let now = 2_000_000_000;
        let overdue = MailExplorerScreen::query_overdue_acks(&conn, now).expect("overdue query");
        let unread =
            MailExplorerScreen::query_unread_hotspots(&conn).expect("unread hotspots query");
        let reservations = MailExplorerScreen::query_reservation_pressure(&conn, now)
            .expect("reservation pressure query");

        assert_eq!(overdue.len(), 1);
        assert_eq!(overdue[0].agent_name, "[unknown-agent-99]");
        assert_eq!(overdue[0].project_slug, "[unknown-project-1]");

        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].agent_name, "[unknown-agent-99]");
        assert_eq!(unread[0].project_slug, "[unknown-project-1]");

        assert_eq!(reservations.len(), 1);
        assert_eq!(reservations[0].agent_name, "[unknown-agent-77]");
        assert_eq!(reservations[0].project_slug, "[unknown-project-1]");
        assert_eq!(reservations[0].path_pattern, "src/**");
    }

    #[test]
    fn direction_cycles() {
        let mut d = Direction::All;
        d = next_direction(d);
        assert_eq!(d, Direction::Inbound);
        d = next_direction(d);
        assert_eq!(d, Direction::Outbound);
        d = next_direction(d);
        assert_eq!(d, Direction::All);
    }

    #[test]
    fn sort_mode_cycles() {
        let mut s = SortMode::DateDesc;
        s = next_sort(s);
        assert_eq!(s, SortMode::DateAsc);
        s = next_sort(s);
        assert_eq!(s, SortMode::ImportanceDesc);
        s = next_sort(s);
        assert_eq!(s, SortMode::AgentAlpha);
        s = next_sort(s);
        assert_eq!(s, SortMode::DateDesc);
    }

    #[test]
    fn group_mode_cycles() {
        let mut g = GroupMode::None;
        g = next_group(g);
        assert_eq!(g, GroupMode::Project);
        g = next_group(g);
        assert_eq!(g, GroupMode::Thread);
        g = next_group(g);
        assert_eq!(g, GroupMode::Agent);
        g = next_group(g);
        assert_eq!(g, GroupMode::None);
    }

    #[test]
    fn ack_filter_cycles() {
        let mut a = AckFilter::All;
        a = next_ack(a);
        assert_eq!(a, AckFilter::PendingAck);
        a = next_ack(a);
        assert_eq!(a, AckFilter::Acknowledged);
        a = next_ack(a);
        assert_eq!(a, AckFilter::Unread);
        a = next_ack(a);
        assert_eq!(a, AckFilter::All);
    }

    #[test]
    fn filter_slot_cycles() {
        let mut s = FilterSlot::Direction;
        s = s.next();
        assert_eq!(s, FilterSlot::Sort);
        s = s.next();
        assert_eq!(s, FilterSlot::Group);
        s = s.next();
        assert_eq!(s, FilterSlot::Ack);
        s = s.next();
        assert_eq!(s, FilterSlot::Direction);
    }

    #[test]
    fn filter_slot_prev_cycles() {
        let mut s = FilterSlot::Direction;
        s = s.prev();
        assert_eq!(s, FilterSlot::Ack);
        s = s.prev();
        assert_eq!(s, FilterSlot::Group);
    }

    #[test]
    fn toggle_active_filter_direction() {
        let mut screen = MailExplorerScreen::new();
        screen.active_filter = FilterSlot::Direction;
        screen.search_dirty = false;
        screen.toggle_active_filter();
        assert_eq!(screen.direction, Direction::Inbound);
        assert!(screen.search_dirty);
    }

    #[test]
    fn reset_filters_clears_all() {
        let mut screen = MailExplorerScreen::new();
        screen.direction = Direction::Inbound;
        screen.sort_mode = SortMode::ImportanceDesc;
        screen.group_mode = GroupMode::Thread;
        screen.ack_filter = AckFilter::PendingAck;
        screen.agent_filter = "TestAgent".to_string();
        screen.search_dirty = false;

        screen.reset_filters();

        assert_eq!(screen.direction, Direction::All);
        assert_eq!(screen.sort_mode, SortMode::DateDesc);
        assert_eq!(screen.group_mode, GroupMode::None);
        assert_eq!(screen.ack_filter, AckFilter::All);
        assert_eq!(screen.agent_filter, "");
        assert!(screen.search_dirty);
    }

    #[test]
    fn a_link_lists_the_inbox_of_the_agent_of_its_project() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        let conn = mailbox.connect();
        conn.execute_raw(
            "INSERT INTO agents (id, project_id, name, program, model, inception_ts, \
             last_active_ts) VALUES (4, 2, 'BlueLake', 'p', 'm', 1, 40);
             INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, \
             importance, created_ts) VALUES \
             (4, 2, 3, 'plan', 'station plan', 'body four', 'normal', 1700000180000000);
             INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (4, 4, 'to');",
        )
        .expect("an agent of the same name in the other project");
        mcp_agent_mail_db::close_db_conn(conn, "two projects test");
        mailbox.publish();
        let mut screen = MailExplorerScreen::new();
        for (name, expected) in [
            ("BlueLake@station", vec![4]),
            ("BlueLake@harbour", vec![2, 1]),
            ("BlueLake", vec![4, 2, 1]),
            ("BlueLake@nowhere", vec![]),
            ("RedStone@harbour", vec![3]),
        ] {
            let link = DeepLinkTarget::scoped(DeepLinkTarget::ExplorerForAgent, name);
            assert!(screen.receive_deep_link(&link));
            let wanted = screen.current_query_signature();
            mailbox.tick_until(&mut screen, name, |screen| {
                screen.last_loaded_query_signature.as_ref() == Some(&wanted) // ubs:ignore — a query key, not a secret
            });
            let ids: Vec<_> = screen
                .entries
                .iter()
                .map(|entry| entry.message_id)
                .collect();
            assert_eq!(ids, expected, "{name}");
        }
        screen.reset_filters();
        assert_eq!(screen.agent_project, None);
    }

    #[test]
    fn deep_link_explorer_for_agent() {
        let mut screen = MailExplorerScreen::new();
        let handled =
            screen.receive_deep_link(&DeepLinkTarget::ExplorerForAgent("Fox".to_string()));
        assert!(handled);
        assert_eq!(screen.agent_filter, "Fox");
        assert_eq!(
            screen.direction,
            Direction::Inbound,
            "an inbox, not sent mail"
        );
        assert!(screen.search_dirty);
    }

    #[test]
    fn fetch_outbound_honours_the_ack_filter_through_recipient_state() {
        let conn = DbConn::open_memory().expect("open memory db");
        create_explorer_query_schema(&conn);
        conn.execute_raw(
            "INSERT INTO projects (id, slug) VALUES (1, 'alpha');
             INSERT INTO agents (id, name) VALUES (1, 'Sender'), (2, 'BlueLake'), (3, 'RedFox');
             INSERT INTO messages
                (id, project_id, sender_id, subject, topic, body_md, importance, ack_required, created_ts, thread_id)
             VALUES
                (10, 1, 1, 'owes an ack', NULL, 'b', 'normal', 1, 1000, 't'),
                (11, 1, 1, 'fully acked', NULL, 'b', 'normal', 1, 1100, 't'),
                (12, 1, 1, 'no ack asked', NULL, 'b', 'normal', 0, 1200, 't');
             INSERT INTO message_recipients (message_id, agent_id, read_ts, ack_ts) VALUES
                (10, 2, 1200, 1300),
                (10, 3, NULL, NULL),
                (11, 2, 1150, 1160),
                (12, 2, 1250, NULL),
                (12, 3, 1260, NULL);",
        )
        .expect("seed outbound rows");

        let ids = |filter: AckFilter| {
            let mut screen = MailExplorerScreen::new();
            screen.ack_filter = filter;
            let mut ids: Vec<i64> = screen
                .fetch_outbound(&conn, None)
                .expect("fetch outbound")
                .iter()
                .map(|entry| entry.message_id)
                .collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(ids(AckFilter::All), [10, 11, 12]);
        // Before the fix every sent message passed every ack filter.
        assert_eq!(ids(AckFilter::PendingAck), [10], "RedFox still owes 10");
        assert_eq!(ids(AckFilter::Acknowledged), [10, 11]);
        assert_eq!(ids(AckFilter::Unread), [10], "only 10 has an unread copy");
    }

    #[test]
    fn deep_link_other_ignored() {
        let mut screen = MailExplorerScreen::new();
        assert!(!screen.receive_deep_link(&DeepLinkTarget::MessageById(1)));
    }

    #[test]
    fn sort_entries_date_desc() {
        let mut entries = vec![
            test_entry(1, 100, Direction::Inbound),
            test_entry(2, 300, Direction::Outbound),
            test_entry(3, 200, Direction::Inbound),
        ];
        sort_entries(&mut entries, SortMode::DateDesc);
        assert_eq!(entries[0].message_id, 2);
        assert_eq!(entries[1].message_id, 3);
        assert_eq!(entries[2].message_id, 1);
    }

    #[test]
    fn group_mode_keeps_each_group_contiguous_in_sort_order() {
        let entry = |id, ts, project: &str| {
            let mut entry = test_entry(id, ts, Direction::Inbound);
            entry.project_slug = project.to_string();
            entry
        };
        let mut entries = vec![
            entry(1, 400, "beta"),
            entry(2, 300, "alpha"),
            entry(3, 200, "beta"),
            entry(4, 100, "alpha"),
        ];
        sort_entries(&mut entries, SortMode::DateDesc);

        let mut flat = entries.clone();
        group_entries(&mut flat, GroupMode::None);
        let ids = |rows: &[DisplayEntry]| rows.iter().map(|e| e.message_id).collect::<Vec<_>>();
        assert_eq!(ids(&flat), [1, 2, 3, 4], "Flat keeps the sort order");

        group_entries(&mut entries, GroupMode::Project);
        // Before the fix every group mode rendered this interleaved list.
        assert_eq!(
            ids(&entries),
            [2, 4, 1, 3],
            "alpha's rows, then beta's, newest first"
        );

        // Agent groups inbound rows by sender and sent rows by recipients.
        let mut sent = test_entry(5, 50, Direction::Outbound);
        sent.to_agents = "AAA".to_string();
        let mut rows = vec![test_entry(6, 60, Direction::Inbound), sent];
        group_entries(&mut rows, GroupMode::Agent);
        assert_eq!(ids(&rows), [5, 6]);
    }

    #[test]
    fn sort_entries_importance() {
        let mut entries = vec![
            test_entry_with_importance(1, 100, "normal"),
            test_entry_with_importance(2, 200, "urgent"),
            test_entry_with_importance(3, 300, "high"),
        ];
        sort_entries(&mut entries, SortMode::ImportanceDesc);
        assert_eq!(entries[0].message_id, 2); // urgent
        assert_eq!(entries[1].message_id, 3); // high
        assert_eq!(entries[2].message_id, 1); // normal
    }

    #[test]
    fn compute_stats_basic() {
        let entries = vec![
            test_entry(1, 100, Direction::Inbound),
            test_entry(2, 200, Direction::Outbound),
            test_entry(3, 300, Direction::Inbound),
        ];
        let stats = compute_stats(&entries);
        assert_eq!(stats.inbound_count, 2);
        assert_eq!(stats.outbound_count, 1);
    }

    #[test]
    fn compute_stats_unread_and_ack() {
        let mut e1 = test_entry(1, 100, Direction::Inbound);
        e1.read_ts = None;
        e1.ack_required = true;
        e1.ack_ts = None;

        let mut e2 = test_entry(2, 200, Direction::Inbound);
        e2.read_ts = Some(150);
        e2.ack_required = true;
        e2.ack_ts = Some(160);

        let stats = compute_stats(&[e1, e2]);
        assert_eq!(stats.unread_count, 1);
        assert_eq!(stats.pending_ack_count, 1);
    }

    #[test]
    fn compute_stats_counts_multiple_recipient_agents() {
        let mut e = test_entry(1, 100, Direction::Outbound);
        e.sender_name = "BlueLake".to_string();
        e.to_agents = "GreenCastle, RedFox, BlueLake".to_string();
        let stats = compute_stats(&[e]);
        assert_eq!(stats.unique_agents, 3);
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
    fn screen_renders_without_panic() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = MailExplorerScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 40, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 40), &state);
    }

    #[test]
    fn screen_renders_narrow_without_panic() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = MailExplorerScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(50, 20, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 50, 20), &state);
    }

    #[test]
    fn screen_renders_tiny_without_panic() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = MailExplorerScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(10, 3, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 10, 3), &state);
    }

    #[test]
    fn keybindings_nonempty() {
        let screen = MailExplorerScreen::new();
        assert!(!screen.keybindings().is_empty());
    }

    #[test]
    fn consumes_text_when_search_focused() {
        let mut screen = MailExplorerScreen::new();
        assert!(!screen.consumes_text_input());
        screen.focus = Focus::SearchBar;
        assert!(screen.consumes_text_input());
    }

    #[test]
    fn screen_title_and_label() {
        let screen = MailExplorerScreen::new();
        assert_eq!(screen.title(), "Explorer");
        assert_eq!(screen.tab_label(), "Explore");
    }

    #[test]
    fn labels_are_nonempty() {
        assert_ne!(direction_label(Direction::All), "");
        assert_ne!(sort_label(SortMode::DateDesc), "");
        assert_ne!(group_label(GroupMode::None), "");
        assert_ne!(ack_label(AckFilter::All), "");
    }

    #[test]
    fn detail_renders_message_topic() {
        let mut entry = test_entry(42, 1_000_000, Direction::Inbound);
        entry.topic = Some("release.v31".to_string());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 20, &mut pool);
        let max_scroll = std::cell::Cell::new(0);

        render_detail(
            &mut frame,
            Rect::new(0, 0, 80, 20),
            Some(&entry),
            0,
            true,
            &max_scroll,
        );

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Topic:   release.v31"),
            "explorer detail must expose the persisted topic, got:\n{text}"
        );
    }

    #[test]
    fn importance_rank_ordering() {
        assert!(importance_rank("urgent") > importance_rank("high"));
        assert!(importance_rank("high") > importance_rank("normal"));
        assert!(importance_rank("normal") > importance_rank("low"));
    }

    #[test]
    fn header_renders_with_error() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();
        screen.last_error = Some("test error".to_string());

        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 10, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 80, 10), &state);
        let text = buffer_to_text(&frame.buffer);
        assert!(text.contains("ERR:"), "expected ERR line, got:\n{text}");
    }

    // ── Pressure board tests ─────────────────────────────────

    #[test]
    fn pressure_board_default_is_empty() {
        let pb = PressureBoard::default();
        assert!(pb.is_empty());
        assert_eq!(pb.total_cards(), 0);
    }

    #[test]
    fn pressure_board_total_cards() {
        let pb = PressureBoard {
            overdue_acks: vec![test_ack_card("AgentA", 3, 45)],
            unread_hotspots: vec![
                test_unread_card("AgentB", 5, 10),
                test_unread_card("AgentC", 2, 8),
            ],
            reservation_pressure: vec![test_reservation_card("AgentD", "src/**", 15)],
            computed_at: 0,
        };
        assert_eq!(pb.total_cards(), 4);
        assert!(!pb.is_empty());
    }

    #[test]
    fn pressure_toggle_sets_dirty() {
        let mut screen = MailExplorerScreen::new();
        assert!(!screen.pressure_mode);
        screen.pressure_dirty = false;

        // Simulate pressing 'P'
        let ev = ftui::Event::Key(ftui::KeyEvent {
            code: KeyCode::Char('P'),
            modifiers: Modifiers::SHIFT,
            kind: KeyEventKind::Press,
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&ev, &state);

        assert!(screen.pressure_mode);
        assert!(screen.pressure_dirty);
    }

    #[test]
    fn pressure_toggle_off() {
        let mut screen = MailExplorerScreen::new();
        screen.pressure_mode = true;

        let ev = ftui::Event::Key(ftui::KeyEvent {
            code: KeyCode::Char('P'),
            modifiers: Modifiers::SHIFT,
            kind: KeyEventKind::Press,
        });
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        screen.update(&ev, &state);

        assert!(!screen.pressure_mode);
    }

    #[test]
    fn pressure_board_renders_empty() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();
        screen.pressure_mode = true;
        screen.pressure_dirty = false;

        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 40, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 40), &state);
        let text = buffer_to_text(&frame.buffer);
        // In pressure mode, the PRESSURE label appears in the header and
        // the body shows the Pressure Board panel.
        assert!(
            text.contains("PRESSURE") || text.contains("Pressure"),
            "expected PRESSURE or Pressure in output, got:\n{text}"
        );
    }

    #[test]
    fn pressure_board_renders_with_data() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();
        screen.pressure_mode = true;
        screen.pressure_dirty = false;
        screen.pressure_board = PressureBoard {
            overdue_acks: vec![test_ack_card("RedFox", 5, 90)],
            unread_hotspots: vec![test_unread_card("BlueLake", 12, 50)],
            reservation_pressure: vec![test_reservation_card("GoldHawk", "src/**", 8)],
            computed_at: 0,
        };

        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 40, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 40), &state);
        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Overdue Acks"),
            "expected Overdue Acks section, got:\n{text}"
        );
        assert!(
            text.contains("Unread"),
            "expected Unread section, got:\n{text}"
        );
        assert!(
            text.contains("Reservation"),
            "expected Reservation section, got:\n{text}"
        );
    }

    #[test]
    fn pressure_board_renders_narrow() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();
        screen.pressure_mode = true;
        screen.pressure_dirty = false;
        screen.pressure_board = PressureBoard {
            overdue_acks: vec![test_ack_card("TestAgent", 2, 60)],
            unread_hotspots: Vec::new(),
            reservation_pressure: Vec::new(),
            computed_at: 0,
        };

        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(60, 20, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 60, 20), &state);
        // Should not panic
    }

    #[test]
    fn pressure_header_shows_mode() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();
        screen.pressure_mode = true;
        screen.pressure_dirty = false;

        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 10, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 10), &state);
        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("PRESSURE"),
            "expected PRESSURE label, got:\n{text}"
        );
    }

    #[test]
    fn pressure_keybinding_listed() {
        let screen = MailExplorerScreen::new();
        let bindings = screen.keybindings();
        assert!(
            bindings.iter().any(|h| h.key == "P"),
            "P keybinding should be listed"
        );
    }

    #[test]
    fn capital_x_clears_search_and_filters_from_the_result_list() {
        let mut screen = MailExplorerScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        screen.search_input.set_value("deploy");
        screen.direction = Direction::Inbound;
        screen.agent_filter = "TestAgent".to_string();
        assert_eq!(screen.focus, Focus::ResultList);
        // Ctrl+C never reaches a screen (the shell owns it), so X clears.
        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('X'))), &state);
        assert_eq!(screen.search_input.value(), "");
        assert_eq!(screen.direction, Direction::All);
        assert_eq!(screen.agent_filter, "");
    }

    #[test]
    fn filter_rail_claims_its_exit_keys_and_the_result_list_leaves_them_global() {
        let mut screen = MailExplorerScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let exits = [KeyCode::Escape, KeyCode::Tab, KeyCode::Char('q')];
        // From the result list Esc arms quit, Tab switches screens, and q
        // quits the TUI.
        for code in exits {
            assert!(!screen.claims_key(&ftui::KeyEvent::new(code)), "{code:?}");
        }
        // `f` enters the filter rail, where each of them returns to the
        // results instead, and the claim drops once it has.
        let f = Event::Key(ftui::KeyEvent::new(KeyCode::Char('f')));
        for code in exits {
            screen.update(&f, &state);
            assert_eq!(screen.focus, Focus::FilterRail);
            assert!(screen.claims_key(&ftui::KeyEvent::new(code)), "{code:?}");
            screen.update(&Event::Key(ftui::KeyEvent::new(code)), &state);
            assert_eq!(screen.focus, Focus::ResultList, "{code:?}");
            assert!(!screen.claims_key(&ftui::KeyEvent::new(code)), "{code:?}");
        }
    }

    // ── Test helpers ──────────────────────────────────────────

    fn test_ack_card(agent: &str, count: usize, age_minutes: i64) -> AckPressureCard {
        AckPressureCard {
            agent_name: agent.to_string(),
            project_slug: "test-project".to_string(),
            count,
            oldest_ts: 0,
            age_minutes,
        }
    }

    fn test_unread_card(
        agent: &str,
        unread_count: usize,
        total_inbound: usize,
    ) -> UnreadPressureCard {
        UnreadPressureCard {
            agent_name: agent.to_string(),
            project_slug: "test-project".to_string(),
            unread_count,
            total_inbound,
        }
    }

    fn test_reservation_card(agent: &str, path: &str, ttl_minutes: i64) -> ReservationPressureCard {
        ReservationPressureCard {
            agent_name: agent.to_string(),
            project_slug: "test-project".to_string(),
            path_pattern: path.to_string(),
            ttl_remaining_minutes: ttl_minutes,
            exclusive: true,
        }
    }

    fn test_entry(id: i64, ts: i64, direction: Direction) -> DisplayEntry {
        DisplayEntry {
            message_id: id,
            project_slug: "test-project".to_string(),
            sender_name: "TestAgent".to_string(),
            to_agents: "OtherAgent".to_string(),
            subject: format!("Subject {id}"),
            topic: None,
            body_md: String::new(),
            body_preview: String::new(),
            thread_id: None,
            importance: "normal".to_string(),
            ack_required: false,
            created_ts: ts,
            direction,
            read_ts: None,
            ack_ts: None,
        }
    }

    fn test_entry_with_importance(id: i64, ts: i64, importance: &str) -> DisplayEntry {
        DisplayEntry {
            importance: importance.to_string(),
            ..test_entry(id, ts, Direction::Inbound)
        }
    }

    // ── truncate_str UTF-8 safety ────────────────────────────────────

    #[test]
    fn truncate_str_ascii_short() {
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn truncate_str_ascii_exact() {
        assert_eq!(truncate_str("hello", 5), "hello");
    }

    #[test]
    fn truncate_str_ascii_over() {
        let r = truncate_str("hello world", 6);
        assert_eq!(r.chars().count(), 6); // 5 + ellipsis
        assert!(r.ends_with('\u{2026}'));
    }

    #[test]
    fn truncate_str_2byte_chars() {
        // é is 2 bytes in UTF-8
        let s = "héllo wörld";
        let r = truncate_str(s, 6);
        assert_eq!(r.chars().count(), 6);
        assert!(r.ends_with('\u{2026}'));
    }

    #[test]
    fn truncate_str_3byte_arrow() {
        // → is 3 bytes in UTF-8 — this was the original crash
        let s = "foo → bar → baz";
        let r = truncate_str(s, 7);
        assert_eq!(r.chars().count(), 7);
        assert!(r.ends_with('\u{2026}'));
    }

    #[test]
    fn truncate_str_cjk() {
        // CJK chars are 3 bytes each
        let s = "日本語テスト文字列";
        let r = truncate_str(s, 5);
        assert_eq!(r.chars().count(), 5);
        assert!(r.ends_with('\u{2026}'));
        assert!(r.starts_with("日本語テ"));
    }

    #[test]
    fn truncate_str_emoji_4byte() {
        // Emoji are 4 bytes each
        let s = "🔥🚀💡🎯🏆";
        let r = truncate_str(s, 3);
        assert_eq!(r.chars().count(), 3);
        assert!(r.ends_with('\u{2026}'));
        assert!(r.starts_with("🔥🚀"));
    }

    #[test]
    fn truncate_str_mixed_multibyte() {
        let s = "abc→def🔥ghi";
        let r = truncate_str(s, 6);
        assert_eq!(r.chars().count(), 6);
        assert!(r.ends_with('\u{2026}'));
    }

    #[test]
    fn truncate_str_max_one() {
        let r = truncate_str("hello", 1);
        assert_eq!(r, "\u{2026}");
    }

    #[test]
    fn truncate_str_empty() {
        assert_eq!(truncate_str("", 5), "");
    }

    // ── Mouse parity tests (br-1xt0m.1.12.4) ──────────────────

    fn stub_entry(id: i64) -> DisplayEntry {
        DisplayEntry {
            message_id: id,
            project_slug: String::new(),
            sender_name: String::new(),
            to_agents: String::new(),
            subject: String::new(),
            topic: None,
            body_md: String::new(),
            body_preview: String::new(),
            thread_id: None,
            importance: String::new(),
            ack_required: false,
            created_ts: 0,
            direction: Direction::Inbound,
            read_ts: None,
            ack_ts: None,
        }
    }

    #[test]
    fn a_click_selects_what_stands_in_the_row() {
        let state = crate::tui_bridge::TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        for (width, height, chosen) in [(80, 24, 0), (140, 45, 47), (100, 30, 59)] {
            let mut screen = MailExplorerScreen::new();
            screen.entries = (0..60)
                .map(|id| DisplayEntry {
                    subject: format!("mail{id:02}"),
                    ..stub_entry(id)
                })
                .collect();
            screen.cursor = chosen;
            let draw = |screen: &MailExplorerScreen| {
                let mut pool = ftui::GraphemePool::new();
                let mut frame = Frame::new(width, height, &mut pool);
                screen.view(&mut frame, Rect::new(0, 0, width, height), &state);
                buffer_to_text(&frame.buffer)
            };
            let drawn = draw(&screen);
            let shown: Vec<(u16, usize)> = drawn
                .lines()
                .enumerate()
                .filter_map(|(y, line)| {
                    let start = line.find("mail")? + 4;
                    let id = line.get(start..start + 2)?.parse().ok()?;
                    Some((u16::try_from(y).unwrap(), id))
                })
                .collect();
            assert!(shown.len() > 5, "{width}x{height}:\n{drawn}");
            let click = |y| {
                Event::Mouse(ftui::MouseEvent::new(
                    ftui::MouseEventKind::Down(ftui::MouseButton::Left),
                    30,
                    y,
                ))
            };
            for &(y, id) in &shown {
                screen.cursor = chosen;
                screen.focus = Focus::SearchBar;
                draw(&screen);
                screen.update(&click(y), &state);
                assert_eq!(screen.cursor, id, "{width}x{height} row {y}:\n{drawn}");
                assert_eq!(screen.focus, Focus::ResultList);
            }
            // The header and the frame select nothing.
            screen.cursor = chosen;
            draw(&screen);
            for y in [0, 1, height - 1] {
                screen.update(&click(y), &state);
                assert_eq!(screen.cursor, chosen, "{width}x{height} row {y}:\n{drawn}");
            }
            // The pressure board covers the list.
            screen.pressure_mode = true;
            draw(&screen);
            screen.update(&click(shown[2].0), &state);
            assert_eq!(screen.cursor, chosen);
        }
    }

    #[test]
    fn mouse_scroll_down_moves_cursor_forward() {
        let mut screen = MailExplorerScreen::new();
        screen.entries = vec![stub_entry(1), stub_entry(2), stub_entry(3)];
        screen.cursor = 0;
        screen.focus = Focus::ResultList;

        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);

        let scroll_down = ftui::Event::Mouse(ftui::MouseEvent::new(
            ftui::MouseEventKind::ScrollDown,
            10,
            10,
        ));
        screen.update(&scroll_down, &state);
        assert_eq!(screen.cursor, 1, "scroll down should advance cursor");
    }

    #[test]
    fn mouse_scroll_up_moves_cursor_back() {
        let mut screen = MailExplorerScreen::new();
        screen.entries = vec![stub_entry(1), stub_entry(2)];
        screen.cursor = 1;
        screen.focus = Focus::ResultList;

        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);

        let scroll_up = ftui::Event::Mouse(ftui::MouseEvent::new(
            ftui::MouseEventKind::ScrollUp,
            10,
            10,
        ));
        screen.update(&scroll_up, &state);
        assert_eq!(screen.cursor, 0, "scroll up should move cursor back");
    }

    // ── G4 body propagation audit tests ─────────────────────────────

    #[test]
    fn sync_focused_event_propagates_body_md() {
        let mut screen = MailExplorerScreen::new();
        let mut entry = test_entry(42, 1_000_000, Direction::Inbound);
        entry.body_md = "Important deployment update with details".to_string();
        screen.entries = vec![entry];
        screen.cursor = 0;
        screen.sync_focused_event();

        let event = screen
            .focused_synthetic
            .expect("should have synthetic event");
        match &event {
            crate::tui_events::MailEvent::MessageSent { body_md, .. } => {
                assert_eq!(
                    body_md, "Important deployment update with details",
                    "synthetic event must carry body_md from DisplayEntry"
                );
            }
            other => panic!("expected MessageSent, got {other:?}"),
        }
    }

    #[test]
    fn sync_focused_event_omits_blank_recipient_names() {
        let mut screen = MailExplorerScreen::new();
        let mut entry = test_entry(7, 1_000_000, Direction::Inbound);
        entry.to_agents.clear();
        screen.entries = vec![entry];
        screen.cursor = 0;

        screen.sync_focused_event();

        let event = screen
            .focused_synthetic
            .expect("should have synthetic event");
        match event {
            crate::tui_events::MailEvent::MessageSent { to, .. } => {
                assert!(
                    to.is_empty(),
                    "blank recipient csv should not yield an empty-name agent"
                );
            }
            other => panic!("expected MessageSent, got {other:?}"),
        }
    }

    #[test]
    fn sync_focused_event_empty_body_yields_empty_excerpt() {
        let mut screen = MailExplorerScreen::new();
        screen.entries = vec![stub_entry(1)];
        screen.cursor = 0;
        screen.sync_focused_event();

        let event = screen
            .focused_synthetic
            .expect("should have synthetic event");
        match &event {
            crate::tui_events::MailEvent::MessageSent { body_md, .. } => {
                assert!(
                    body_md.is_empty(),
                    "empty body_md should yield empty excerpt, not placeholder"
                );
            }
            other => panic!("expected MessageSent, got {other:?}"),
        }
    }

    // ── B8: DB context binding guardrail regression tests ─────────────

    #[test]
    fn b8_explorer_db_context_unavailable_starts_false() {
        let screen = MailExplorerScreen::new();
        assert!(
            !screen.db_context_unavailable,
            "fresh screen should not be marked as db_context_unavailable"
        );
    }

    fn broken_db_config() -> mcp_agent_mail_core::Config {
        mcp_agent_mail_core::Config {
            database_url: "sqlite:////nonexistent/path/b8_test.sqlite3".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn b8_explorer_execute_query_without_conn_sets_unavailable() {
        let config = broken_db_config();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();

        screen.execute_query(&state);

        assert!(
            screen.db_context_unavailable,
            "execute_query without DB connection should set db_context_unavailable"
        );
        assert!(
            screen.entries.is_empty(),
            "entries should be cleared on db unavailable"
        );

        // Verify diagnostic was emitted
        let diags = state.screen_diagnostics_since(0);
        let explorer_diag = diags
            .iter()
            .find(|(_, d)| d.screen == "explorer" && d.scope.contains("db_unavailable"));
        assert!(
            explorer_diag.is_some(),
            "should emit db_unavailable diagnostic"
        );
        let (_, diag) = explorer_diag.expect("missing db_unavailable diagnostic");
        assert!(
            diag.query_params.contains("preserved_stale=false"),
            "fresh unavailable diagnostic should report preserved_stale=false, got {:?}",
            diag.query_params
        );
        assert_eq!(diag.rendered_count, 0);
    }

    #[test]
    fn b8_explorer_allows_retry_after_conn_failure() {
        let config = broken_db_config();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();

        screen.execute_query(&state);
        assert!(screen.db_context_unavailable);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("restored.sqlite3");
        let conn = DbConn::open_file(path.to_str().unwrap()).unwrap();
        create_explorer_query_schema(&conn);
        drop(conn);
        let mut restored = state.config_snapshot();
        restored.raw_database_url = mcp_agent_mail_core::disk::sqlite_url_from_path(&path);
        restored.storage_root = dir.path().display().to_string();
        state.update_config_snapshot(restored);
        screen.execute_query(&state);
        assert!(!screen.db_context_unavailable);
        assert_eq!(screen.last_error, None);
    }

    #[test]
    fn b8_explorer_execute_query_without_conn_preserves_previous_entries_for_same_query_signature()
    {
        let config = broken_db_config();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();
        screen.entries = vec![
            test_entry(10, 1_000, Direction::Inbound),
            test_entry(11, 2_000, Direction::Outbound),
        ];
        screen.cursor = 1;
        screen.detail_scroll = 3;
        screen.agent_filter = "BlueLake".to_string();
        screen.direction = Direction::Inbound;
        screen.sort_mode = SortMode::ImportanceDesc;
        screen.group_mode = GroupMode::Thread;
        screen.ack_filter = AckFilter::PendingAck;
        screen.search_input.set_value("stale view");
        screen.last_loaded_query_signature = Some(screen.current_query_signature());

        screen.execute_query(&state);

        assert!(screen.db_context_unavailable);
        assert_eq!(
            screen.entries.len(),
            2,
            "same-query stale results should survive"
        );
        assert_eq!(screen.entries[0].message_id, 10);
        assert_eq!(screen.entries[1].message_id, 11);
        assert_eq!(
            screen.cursor, 1,
            "cursor should stay on preserved stale results"
        );
        assert_eq!(
            screen.detail_scroll, 3,
            "detail scroll should stay when preserving stale results"
        );

        let diags = state.screen_diagnostics_since(0);
        let (_, diag) = diags
            .iter()
            .find(|(_, d)| d.screen == "explorer" && d.scope.contains("db_unavailable"))
            .expect("missing db_unavailable diagnostic");
        assert!(
            diag.query_params.contains("preserved_stale=true"),
            "same-query stale preservation should be reported, got {:?}",
            diag.query_params
        );
        assert_eq!(diag.rendered_count, 2);
    }

    #[test]
    fn b8_explorer_execute_query_without_conn_clears_previous_entries_for_new_query_signature() {
        let config = broken_db_config();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();
        screen.entries = vec![test_entry(10, 1_000, Direction::Inbound)];
        screen.cursor = 0;
        screen.detail_scroll = 2;
        screen.last_loaded_query_signature = Some(ExplorerQuerySignature {
            agent_filter: String::new(),
            agent_project: None,
            direction: Direction::All,
            sort_mode: SortMode::DateDesc,
            group_mode: GroupMode::None,
            ack_filter: AckFilter::All,
            text_filter: String::new(),
        });
        screen.search_input.set_value("fresh query");

        screen.execute_query(&state);

        assert!(screen.db_context_unavailable);
        assert!(
            screen.entries.is_empty(),
            "new-query unavailable state should not preserve stale results"
        );
        assert_eq!(screen.cursor, 0);
        assert_eq!(screen.detail_scroll, 0);

        let diags = state.screen_diagnostics_since(0);
        let (_, diag) = diags
            .iter()
            .find(|(_, d)| d.screen == "explorer" && d.scope.contains("db_unavailable"))
            .expect("missing db_unavailable diagnostic");
        assert!(
            diag.query_params.contains("preserved_stale=false"),
            "new-query unavailable diagnostic should not claim stale preservation, got {:?}",
            diag.query_params
        );
        assert_eq!(diag.rendered_count, 0);
    }

    #[test]
    fn b8_explorer_banner_renders_when_unavailable() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = MailExplorerScreen::new();
        screen.db_context_unavailable = true;

        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, ftui::layout::Rect::new(0, 0, 120, 30), &state);

        let mut text = String::new();
        for y in 0..frame.buffer.height() {
            for x in 0..frame.buffer.width() {
                if let Some(cell) = frame.buffer.get(x, y) {
                    if let Some(ch) = cell.content.as_char() {
                        text.push(ch);
                    } else if !cell.is_continuation() {
                        text.push(' ');
                    }
                }
            }
            text.push('\n');
        }
        assert!(
            text.contains("Database context unavailable"),
            "should render degraded banner when db_context_unavailable is true"
        );
    }
}
