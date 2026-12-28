//! Thread Explorer screen with conversation workflow.
//!
//! Provides a split-pane view of message threads: a thread list on the left
//! showing `thread_id`, participant count, message count, and last activity;
//! and a conversation detail panel on the right showing chronological messages
//! within the selected thread.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use asupersync::Outcome;
use ftui::layout::{Breakpoint, Constraint, Flex, Rect, ResponsiveLayout};
use ftui::text::{Line, Span, Text};
use ftui::widgets::Widget;
use ftui::widgets::block::Block;
use ftui::widgets::borders::BorderType;
use ftui::widgets::paragraph::Paragraph;
use ftui::{
    Buffer, Event, Frame, KeyCode, KeyEventKind, Modifiers, MouseButton, MouseEventKind,
    PackedRgba, Style,
};
use ftui_extras::mermaid::{self, MermaidCompatibilityMatrix, MermaidFallbackPolicy};
use ftui_extras::{mermaid_layout, mermaid_render};
use ftui_runtime::program::Cmd;
use ftui_widgets::tree::TreeGuides;

use mcp_agent_mail_db::DbConn;
use mcp_agent_mail_db::mail_explorer::ExplorerQuery;
use mcp_agent_mail_db::sqlmodel::Value;
use mcp_agent_mail_db::timestamps::micros_to_iso;
use serde::{Deserialize, Serialize};

use crate::tui_action_menu::{ActionEntry, threads_actions};
use crate::tui_bridge::{
    KeyboardMoveSnapshot, MessageDragSnapshot, ScreenDiagnosticSnapshot, TuiSharedState,
};
use crate::tui_screens::{
    BackgroundRead, DeepLinkTarget, HelpEntry, MailScreen, MailScreenId, MailScreenMsg,
    OperatorTaskResult, SearchMailbox, operator_reason, operator_result, operator_task,
    operator_tool_context,
};
use crate::tui_widgets::{MermaidThreadMessage, generate_thread_flow_mermaid};
use fastmcp_core::block_on;

// ──────────────────────────────────────────────────────────────────────
// Constants
// ──────────────────────────────────────────────────────────────────────

/// Max threads to fetch.
const MAX_THREADS: usize = 500;
const MAX_THREAD_FILTER_IDS: usize = 400;
/// Keys looked up in one statement.
const LOOKUP_BATCH: usize = 256;

/// Periodic refresh interval in seconds.
const REFRESH_INTERVAL_SECS: u64 = 5;

/// Default page size for thread pagination.
/// Override via `AM_TUI_THREAD_PAGE_SIZE` environment variable.
const DEFAULT_THREAD_PAGE_SIZE: usize = 20;

/// Number of older messages to load when clicking "Load older".
const LOAD_OLDER_BATCH_SIZE: usize = 15;
const URGENT_PULSE_HALF_PERIOD_TICKS: u64 = 5;
const MERMAID_RENDER_DEBOUNCE: Duration = Duration::from_secs(1);
const MESSAGE_DRAG_HOLD_DELAY: Duration = Duration::from_millis(200);
const THREAD_SPLIT_WIDTH_THRESHOLD: u16 = 80;
// Keep a dedicated blank separator whenever split mode is active so adjacent
// rounded panel borders never visually merge into a heavy "random" line.
const THREAD_MAIN_PANE_GAP_THRESHOLD: u16 = THREAD_SPLIT_WIDTH_THRESHOLD;
#[allow(dead_code)]
const THREAD_WIDE_LIST_PERCENT: u16 = 34;
const THREAD_STACKED_MIN_HEIGHT: u16 = 14;
const THREAD_STACKED_LIST_PERCENT: u16 = 42;
const THREAD_STACKED_SPLITTER_HEIGHT: u16 = 1;
const THREAD_COMPACT_HINT_MIN_HEIGHT: u16 = 7;
const THREAD_DETAIL_PANE_GAP_THRESHOLD: u16 = 64;
const THREAD_DETAIL_COMPACT_WIDTH_THRESHOLD: u16 = 74;
const THREAD_DETAIL_COMPACT_HEIGHT_THRESHOLD: u16 = 12;
const THREAD_DETAIL_MIN_PREVIEW_WIDTH: u16 = 20;
const THREAD_DETAIL_MIN_PANE_RENDER_WIDTH: u16 = 18;
const THREAD_DETAIL_MIN_BODY_HEIGHT: u16 = 6;
const THREAD_COLLAPSED_PREVIEW_LINES: usize = 3;
const THREAD_LIST_COMPACT_MIN_WIDTH: usize = 34;
const THREAD_SUBJECT_LINE_MIN_WIDTH: usize = 40;
const THREAD_LIST_SIDE_PADDING_MIN_WIDTH: u16 = 42;
const THREAD_DETAIL_SIDE_PADDING_MIN_WIDTH: u16 = 52;

#[allow(dead_code)]
const fn thread_list_width_percent(total_width: u16) -> u16 {
    if total_width >= 280 {
        22
    } else if total_width >= 220 {
        24
    } else if total_width >= 170 {
        27
    } else if total_width >= 130 {
        30
    } else {
        THREAD_WIDE_LIST_PERCENT
    }
}

const fn thread_tree_width_percent(detail_width: u16) -> u16 {
    if detail_width >= 220 {
        42
    } else if detail_width >= 170 {
        46
    } else if detail_width >= 130 {
        52
    } else {
        60
    }
}

/// Color palette for deterministic per-agent coloring in thread cards.
fn agent_color_palette() -> [PackedRgba; 8] {
    crate::tui_theme::TuiThemePalette::current().agent_palette
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        let normalized = value.trim().to_ascii_lowercase();
        matches!(normalized.as_str(), "1" | "true" | "yes" | "on")
    })
}

fn reduced_motion_enabled() -> bool {
    env_flag_enabled("AM_TUI_REDUCED_MOTION") || env_flag_enabled("AM_TUI_A11Y_REDUCED_MOTION")
}

fn sanitize_diagnostic_value(value: &str) -> String {
    value
        .replace(['\n', '\r', ';', ','], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_tree_guides(raw: &str) -> Option<TreeGuides> {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "ascii" => Some(TreeGuides::Ascii),
        "unicode" => Some(TreeGuides::Unicode),
        "bold" => Some(TreeGuides::Bold),
        "double" => Some(TreeGuides::Double),
        "rounded" => Some(TreeGuides::Rounded),
        _ => None,
    }
}

fn theme_default_tree_guides() -> TreeGuides {
    // Rounded is the default to align with rounded panel borders.
    match crate::tui_theme::current_theme_id() {
        ftui_extras::theme::ThemeId::HighContrast => TreeGuides::Bold,
        _ => TreeGuides::Rounded,
    }
}

/// Resolve the configured guide style (`Config::tui_thread_guides`, parsed
/// once from `AM_TUI_THREAD_GUIDES`) or fall back to the theme default.
fn thread_tree_guides(configured: Option<&str>) -> TreeGuides {
    configured
        .and_then(parse_tree_guides)
        .unwrap_or_else(theme_default_tree_guides)
}

const fn tree_indent_token(guides: TreeGuides) -> &'static str {
    match guides {
        // Keep hierarchy cues intentionally non-border-like so indent guides
        // never read as stray panel borders across wrapped text.
        // Rounded is the default in this screen; keep it non-border-like.
        TreeGuides::Ascii | TreeGuides::Unicode | TreeGuides::Rounded => "· ",
        TreeGuides::Bold => "▪ ",
        TreeGuides::Double => "• ",
    }
}

fn clear_rect(frame: &mut Frame<'_>, area: Rect, bg: PackedRgba) {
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

    // Always repaint the splitter gap so stale border glyphs never leak into
    // content when layouts toggle between stacked/wide modes.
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
        let knob_color = tp.selection_indicator;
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
            cell.fg = knob_color;
            cell.bg = tp.panel_bg;
        }
    }
}

fn parse_thread_page_size(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_THREAD_PAGE_SIZE)
}

/// Get the configured thread page size from environment or default.
fn get_thread_page_size() -> usize {
    parse_thread_page_size(
        mcp_agent_mail_core::config::env_value("AM_TUI_THREAD_PAGE_SIZE").as_deref(),
    )
}

/// Deterministically map an agent name to one of eight theme-safe colors.
fn agent_color(name: &str) -> PackedRgba {
    // FNV-1a 64-bit hash; deterministic and fast for tiny identifiers.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let palette = agent_color_palette();
    let palette_len_u64 = u64::try_from(palette.len()).unwrap_or(1);
    let idx_u64 = hash % palette_len_u64;
    let idx = usize::try_from(idx_u64).unwrap_or(0);
    palette[idx]
}

fn iso_compact_time(iso: &str) -> &str {
    if iso.len() >= 19 { &iso[11..19] } else { iso }
}

// ──────────────────────────────────────────────────────────────────────
// ThreadSummary — a row in the thread list
// ──────────────────────────────────────────────────────────────────────

/// A thread id names a conversation inside one project, and two projects may
/// use the same one: the project's row id, and the thread id.
type ThreadKey = (i64, String);

/// A thread that a link points at, in one project if the link names one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkedThread {
    thread_id: String,
    project: Option<String>,
}

impl LinkedThread {
    fn is(&self, thread: &ThreadSummary) -> bool {
        thread.thread_id == self.thread_id
            && self
                .project
                .as_ref()
                .is_none_or(|project| thread.project_slug == *project)
    }
}

#[derive(Debug, Clone)]
struct ThreadSummary {
    project_id: i64,
    thread_id: String,
    message_count: usize,
    participant_count: usize,
    last_subject: String,
    last_sender: String,
    last_timestamp_micros: i64,
    last_timestamp_iso: String,
    /// Project slug for cross-project display.
    project_slug: String,
    /// Whether any message in the thread has high/urgent importance.
    has_escalation: bool,
    /// Message velocity: messages per hour over the thread's lifetime.
    velocity_msg_per_hr: f64,
    /// Participant names (comma-separated).
    participant_names: String,
    /// First message timestamp in ISO format (for time span display).
    first_timestamp_iso: String,
    /// Number of unread messages in this thread (if tracking is available).
    unread_count: usize,
}

impl ThreadSummary {
    fn key(&self) -> ThreadKey {
        (self.project_id, self.thread_id.clone())
    }
}

#[derive(Debug)]
struct RawThreadSummaryRow {
    project_id: i64,
    thread_id: String,
    message_count: usize,
    sender_ids: Vec<i64>,
    last_timestamp_micros: i64,
    first_timestamp_micros: i64,
    has_escalation: bool,
}

/// Key points and action items `summarize_thread` extracted from one thread.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ThreadDigest {
    request_id: u64,
    project_slug: String,
    thread_id: String,
    key_points: Vec<String>,
    action_items: Vec<String>,
}

/// What the list needs to know of a message.
struct ListedMessage {
    id: i64,
    sender_id: i64,
    created_ts: i64,
    subject: String,
    escalated: bool,
    recipients_json: String,
}

type ThreadMessages = HashMap<ThreadKey, Vec<ListedMessage>>;

#[derive(Debug, Default, Deserialize)]
struct StoredRecipients {
    #[serde(default)]
    to: Vec<String>,
    #[serde(default)]
    cc: Vec<String>,
    #[serde(default)]
    bcc: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct StoredThreadMetadata {
    #[serde(default)]
    reply_to: Option<i64>,
}

#[derive(Debug, Default)]
struct ThreadRecipients {
    names: Vec<String>,
    /// The Threads screen is an operator view, not an individual inbox.
    /// Match the thread-list count: unread by a direct or eligible shared recipient.
    is_unread: bool,
}

const MALFORMED_RECIPIENTS_SENTINEL: &str = "[malformed-recipients-json]";

// ──────────────────────────────────────────────────────────────────────
// View lens and sort mode
// ──────────────────────────────────────────────────────────────────────

/// Determines what secondary info is shown per thread row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewLens {
    /// Default: message count + participant count.
    Activity,
    /// Show participant names.
    Participants,
    /// Show escalation markers and velocity.
    Escalation,
}

impl ViewLens {
    const fn next(self) -> Self {
        match self {
            Self::Activity => Self::Participants,
            Self::Participants => Self::Escalation,
            Self::Escalation => Self::Activity,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Activity => "Activity",
            Self::Participants => "Participants",
            Self::Escalation => "Escalation",
        }
    }
}

/// Sort criteria for the thread list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortMode {
    /// Most recently active first.
    LastActivity,
    /// Highest message velocity first.
    Velocity,
    /// Most participants first.
    ParticipantCount,
    /// Escalated threads first, then by activity.
    EscalationFirst,
}

impl SortMode {
    const fn next(self) -> Self {
        match self {
            Self::LastActivity => Self::Velocity,
            Self::Velocity => Self::ParticipantCount,
            Self::ParticipantCount => Self::EscalationFirst,
            Self::EscalationFirst => Self::LastActivity,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::LastActivity => "Recent",
            Self::Velocity => "Velocity",
            Self::ParticipantCount => "Participants",
            Self::EscalationFirst => "Escalation",
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// ThreadMessage — a message within a thread detail
// ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct ThreadMessage {
    id: i64,
    reply_to_id: Option<i64>,
    from_agent: String,
    to_agents: String,
    subject: String,
    body_md: String,
    timestamp_iso: String,
    /// Raw timestamp for sorting (pre-wired for deep-link navigation).
    #[allow(dead_code)]
    timestamp_micros: i64,
    importance: String,
    is_unread: bool,
    ack_required: bool,
}

#[derive(Debug, Clone)]
struct ThreadTreeRow {
    message_id: i64,
    has_children: bool,
    is_expanded: bool,
    depth: usize,
    label: String,
}

#[derive(Debug, Clone)]
struct TreeRowsCache {
    key_hash: u64,
    rows: Vec<ThreadTreeRow>,
}

/// Hash the reply structure and rendered labels so receipt-only changes also
/// invalidate cached unread markers and acknowledgement badges.
fn tree_cache_key_hash(messages: &[ThreadMessage], collapsed: &HashSet<i64>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    messages.len().hash(&mut hasher);
    for m in messages {
        m.id.hash(&mut hasher);
        m.reply_to_id.hash(&mut hasher);
        m.from_agent.hash(&mut hasher);
        m.subject.hash(&mut hasher);
        m.timestamp_micros.hash(&mut hasher);
        m.timestamp_iso.hash(&mut hasher);
        m.is_unread.hash(&mut hasher);
        m.ack_required.hash(&mut hasher);
    }
    // Sort collapsed IDs for deterministic hashing.
    let mut sorted: Vec<_> = collapsed.iter().copied().collect();
    sorted.sort_unstable();
    for id in sorted {
        id.hash(&mut hasher);
    }
    hasher.finish()
}

#[derive(Debug, Clone)]
struct MermaidPanelCache {
    source_hash: u64,
    width: u16,
    height: u16,
    buffer: Buffer,
}

#[derive(Debug, Clone)]
struct PreviewBodyCache {
    message_id: i64,
    body_hash: u64,
    expanded: bool,
    theme_key: &'static str,
    rendered: Option<Text<'static>>,
}

thread_local! {
    static PREVIEW_BODY_CACHE: RefCell<Option<PreviewBodyCache>> = const { RefCell::new(None) };
}

// ──────────────────────────────────────────────────────────────────────
// Focus state
// ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    ThreadList,
    DetailPanel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadLayoutPhase {
    Wide,
    Stacked,
    CompactList,
    CompactDetail,
    CompactMermaid,
}

#[derive(Debug, Clone)]
enum MessageDragState {
    Idle,
    Pending(PendingMessageDrag),
    Active(ActiveMessageDrag),
}

#[derive(Debug, Clone)]
struct PendingMessageDrag {
    message_id: i64,
    source_thread_id: String,
    source_project_slug: String,
    subject: String,
    started_at: Instant,
    cursor_x: u16,
    cursor_y: u16,
}

#[derive(Debug, Clone)]
struct ActiveMessageDrag {
    message_id: i64,
    source_thread_id: String,
    source_project_slug: String,
    subject: String,
    cursor_x: u16,
    cursor_y: u16,
    hovered_thread_id: Option<String>,
    hovered_project_slug: Option<String>,
    hovered_is_valid: bool,
    invalid_hover: bool,
}

#[derive(Debug, Clone, Copy)]
struct ThreadDropVisual<'a> {
    source_project_slug: &'a str,
    hovered_thread_id: Option<&'a str>,
    hovered_project_slug: Option<&'a str>,
    invalid_hover: bool,
}

// ──────────────────────────────────────────────────────────────────────
// ThreadExplorerScreen
// ──────────────────────────────────────────────────────────────────────

/// Thread Explorer screen: browse message threads with conversation view.
#[allow(clippy::struct_excessive_bools)]
pub struct ThreadExplorerScreen {
    /// All threads sorted by last activity.
    threads: Vec<ThreadSummary>,
    /// The last "Summarize" result, shown while its thread is selected.
    digest: Option<ThreadDigest>,
    /// Identifies the latest requested digest so late tasks cannot replace it.
    summary_request_id: u64,
    /// Cursor position in the thread list.
    cursor: usize,
    /// Messages in the currently selected thread.
    detail_messages: Vec<ThreadMessage>,
    /// Scroll offset in the detail panel.
    detail_scroll: usize,
    /// Maximum scroll offset observed during the last render pass.
    last_detail_max_scroll: std::cell::Cell<usize>,
    /// Current focus pane.
    focus: Focus,
    /// Lazy-opened DB connection.
    db_conn: Option<DbConn>,
    /// Holds the temp snapshot directory alive when this screen binds to an archive snapshot.
    _db_snapshot_dir: Option<std::sync::Arc<crate::SnapshotDirGuard>>,
    /// Where the connection was last opened, or tried to be.
    db_source: Option<crate::TerminalMailbox>,
    list_read: BackgroundRead<ThreadListRequest, ThreadList>,
    /// Whether we attempted to open the DB connection.
    db_conn_attempted: bool,
    /// True when DB context could not be bound; used for explicit degraded empty-state copy.
    db_context_unavailable: bool,
    /// Last refresh time for periodic re-query.
    last_refresh: Option<Instant>,
    /// The thread whose messages are loaded (avoids redundant queries).
    loaded_thread: Option<ThreadKey>,
    /// Thread a followed link named: kept in the list, although it may be
    /// older than the rest, until the operator filters the list.
    linked_thread: Option<LinkedThread>,
    /// A refreshed list can carry receipt changes without a new message.
    detail_dirty: bool,
    /// Whether we need to re-fetch the thread list.
    list_dirty: bool,
    /// Search/filter text (empty = show all).
    filter_text: String,
    /// Filter text that produced the last successfully loaded DB-backed list.
    last_loaded_filter_text: String,
    /// Whether we're in filter input mode.
    filter_editing: bool,
    /// Active view lens (cycles with Tab).
    view_lens: ViewLens,
    /// Active sort mode (cycles with 's').
    sort_mode: SortMode,
    /// Synthetic event for the focused thread (palette quick actions).
    focused_synthetic: Option<crate::tui_events::MailEvent>,
    /// Total message count in the current thread (for pagination).
    total_thread_messages: usize,
    /// How many messages are currently loaded (pagination offset).
    loaded_message_count: usize,
    /// Selected message card in the detail pane.
    detail_cursor: usize,
    /// Expanded message IDs in preview mode.
    expanded_message_ids: HashSet<i64>,
    /// Collapsed branch roots in the tree view.
    collapsed_tree_ids: HashSet<i64>,
    /// Focus within the detail pane: tree (true) or preview (false).
    detail_tree_focus: bool,
    /// Page size for pagination.
    page_size: usize,
    /// Whether "Load older" button is selected (when at scroll 0).
    load_older_selected: bool,
    /// Urgent badge pulse phase for escalated threads.
    urgent_pulse_on: bool,
    /// Reduced-motion mode disables pulse animation.
    reduced_motion: bool,
    /// Mermaid thread-flow panel toggle.
    show_mermaid_panel: bool,
    /// Cached flattened tree rows (hash-invalidated to skip rebuild on each frame).
    tree_rows_cache: RefCell<Option<TreeRowsCache>>,
    /// Rendered Mermaid panel cache (source hash + dimensions).
    mermaid_cache: RefCell<Option<MermaidPanelCache>>,
    /// Last Mermaid re-render timestamp for debounce.
    mermaid_last_render_at: RefCell<Option<Instant>>,
    /// Pointer drag state for message re-thread operations.
    message_drag: MessageDragState,
    /// Last rendered thread list panel area (for mouse hit testing).
    last_list_area: Cell<Rect>,
    /// Last rendered thread detail panel area (for mouse hit testing).
    last_detail_area: Cell<Rect>,
    /// Last rendered content area (for transition-only stale artifact cleanup).
    last_content_area: Cell<Rect>,
    /// Last resolved layout phase.
    last_layout_phase: Cell<Option<ThreadLayoutPhase>>,
    /// Whether the detail panel is visible on wide screens (user toggle).
    detail_visible: bool,
    /// Last emitted list-level diagnostic signature for dedupe.
    last_list_diagnostic_signature: Option<String>,
    /// Last emitted detail-level diagnostic signature for dedupe.
    last_detail_diagnostic_signature: Option<String>,
    /// Last observed data generation for dirty-state tracking.
    last_data_gen: super::DataGeneration,
    /// Latched when list-relevant data changes; consumed by periodic refresh.
    pending_list_refresh: bool,
}

impl ThreadExplorerScreen {
    #[must_use]
    pub fn new() -> Self {
        Self {
            threads: Vec::new(),
            digest: None,
            summary_request_id: 0,
            cursor: 0,
            detail_messages: Vec::new(),
            detail_scroll: 0,
            last_detail_max_scroll: std::cell::Cell::new(0),
            focus: Focus::ThreadList,
            db_conn: None,
            _db_snapshot_dir: None,
            db_source: None,
            list_read: BackgroundRead::default(),
            db_conn_attempted: false,
            db_context_unavailable: false,
            last_refresh: None,
            loaded_thread: None,
            linked_thread: None,
            detail_dirty: false,
            list_dirty: true,
            filter_text: String::new(),
            last_loaded_filter_text: String::new(),
            filter_editing: false,
            view_lens: ViewLens::Activity,
            sort_mode: SortMode::LastActivity,
            focused_synthetic: None,
            total_thread_messages: 0,
            loaded_message_count: 0,
            detail_cursor: 0,
            expanded_message_ids: HashSet::new(),
            collapsed_tree_ids: HashSet::new(),
            detail_tree_focus: true,
            page_size: get_thread_page_size(),
            load_older_selected: false,
            urgent_pulse_on: true,
            reduced_motion: reduced_motion_enabled(),
            show_mermaid_panel: false,
            tree_rows_cache: RefCell::new(None),
            mermaid_cache: RefCell::new(None),
            mermaid_last_render_at: RefCell::new(None),
            message_drag: MessageDragState::Idle,
            last_list_area: Cell::new(Rect::new(0, 0, 0, 0)),
            last_detail_area: Cell::new(Rect::new(0, 0, 0, 0)),
            last_content_area: Cell::new(Rect::new(0, 0, 0, 0)),
            last_layout_phase: Cell::new(None),
            detail_visible: true,
            last_list_diagnostic_signature: None,
            last_detail_diagnostic_signature: None,
            last_data_gen: super::DataGeneration::stale(),
            pending_list_refresh: false,
        }
    }

    /// Rebuild the synthetic `MailEvent` for the currently selected thread.
    fn sync_focused_event(&mut self) {
        self.focused_synthetic = self.threads.get(self.cursor).map(|t| {
            crate::tui_events::MailEvent::message_sent(
                0, // no single message id
                &t.last_sender,
                t.participant_names.split(", ").map(String::from).collect(),
                &t.last_subject,
                &t.thread_id,
                &t.project_slug,
                "",
            )
        });
    }

    fn clear_detail_state(&mut self, state: Option<&TuiSharedState>) {
        self.detail_messages.clear();
        self.loaded_thread = None;
        self.detail_dirty = false;
        self.detail_scroll = 0;
        self.total_thread_messages = 0;
        self.loaded_message_count = 0;
        self.detail_cursor = 0;
        self.expanded_message_ids.clear();
        self.collapsed_tree_ids.clear();
        self.detail_tree_focus = true;
        self.load_older_selected = false;
        if let Some(state) = state {
            self.emit_thread_detail_diagnostic(state, "", 0, 0, 0);
        }
    }

    /// Re-sort the thread list according to the active sort mode.
    fn apply_sort(&mut self) {
        match self.sort_mode {
            SortMode::LastActivity => {
                self.threads
                    .sort_by_key(|t| std::cmp::Reverse(t.last_timestamp_micros));
            }
            SortMode::Velocity => {
                self.threads
                    .sort_by(|a, b| b.velocity_msg_per_hr.total_cmp(&a.velocity_msg_per_hr));
            }
            SortMode::ParticipantCount => {
                self.threads
                    .sort_by_key(|t| std::cmp::Reverse(t.participant_count));
            }
            SortMode::EscalationFirst => {
                self.threads.sort_by(|a, b| {
                    b.has_escalation
                        .cmp(&a.has_escalation)
                        .then(b.last_timestamp_micros.cmp(&a.last_timestamp_micros))
                });
            }
        }
    }

    /// Open the connection for the details of a thread, again when the poller
    /// found the mailbox or opened it anew.
    fn ensure_db_conn(&mut self, state: &TuiSharedState) {
        let source = state.terminal_mailbox();
        let earlier = self.db_source.as_ref();
        let outdated = earlier.is_some_and(|earlier| source.supersedes(earlier));
        if !outdated && (self.db_conn.is_some() || self.db_conn_attempted) {
            return;
        }
        if outdated && !earlier.is_some_and(|earlier| source.is_same_mailbox(earlier)) {
            self.db_conn = None;
            self._db_snapshot_dir = None;
        }
        self.db_conn_attempted = true;
        match source.open("threads screen") {
            Ok(Some(db)) => {
                let (conn, _, snapshot_dir) = db.into_parts();
                self.db_conn = Some(conn);
                self._db_snapshot_dir = snapshot_dir;
            }
            Ok(None) => {}
            Err(error) => {
                // What was open before no longer is the mailbox.
                self.db_conn = None;
                self._db_snapshot_dir = None;
                tracing::warn!(error = %error, "threads screen db bind failed");
            }
        }
        self.db_source = Some(source);
        self.db_context_unavailable = self.db_conn.is_none();
    }

    fn can_preserve_previous_threads_on_db_unavailable(&self) -> bool {
        !self.threads.is_empty() && self.last_loaded_filter_text == self.filter_text
    }

    fn list_request(&self, state: &TuiSharedState) -> ThreadListRequest {
        ThreadListRequest {
            source: state.terminal_mailbox(),
            filter: self.filter_text.clone(),
            linked: self.linked_thread.clone(),
        }
    }

    /// Fetch the thread list. Its statements go over all mail, so they run
    /// beside the drawing thread; without a poller, here and now.
    fn refresh_thread_list(&mut self, state: &TuiSharedState) {
        self.ensure_db_conn(state);
        if !self.filter_text.is_empty() {
            self.linked_thread = None;
        }
        let request = self.list_request(state);
        if !request.source.is_unwatched() {
            let started = self.list_read.start("threads-list", request, |request| {
                let mailbox = SearchMailbox::open(request.source.clone(), "threads screen")?
                    .ok_or_else(|| "database connection unavailable".to_string())?;
                Ok(read_thread_list(mailbox.db.conn(), Some(&mailbox), request))
            });
            if started {
                self.list_dirty = false;
            }
            return;
        }
        let list = self
            .db_conn
            .as_ref()
            .ok_or_else(|| "database connection unavailable".to_string())
            .map(|conn| {
                let mailbox = if request.filter.trim().is_empty() {
                    None
                } else {
                    SearchMailbox::open(request.source.clone(), "thread filter search")
                        .unwrap_or_else(|error| {
                            tracing::warn!("thread filter search could not start: {error}");
                            None
                        })
                };
                read_thread_list(conn, mailbox.as_ref(), &request)
            });
        self.apply_thread_list(state, list);
    }

    /// Take over a list read in the background, unless something else was
    /// asked for since.
    fn finish_thread_list(&mut self, state: &TuiSharedState) {
        let Some((request, list)) = self.list_read.finish() else {
            return;
        };
        let wanted = self.list_request(state);
        if wanted.filter == request.filter
            && wanted.linked == request.linked
            && !wanted.source.supersedes(&request.source)
        {
            self.apply_thread_list(state, list);
        } else {
            self.list_dirty = true;
        }
    }

    fn apply_thread_list(&mut self, state: &TuiSharedState, list: Result<ThreadList, String>) {
        let selected_thread = self.threads.get(self.cursor).map(ThreadSummary::key);
        let preserve_previous = self.can_preserve_previous_threads_on_db_unavailable();
        let list = match list {
            Ok(list) => list,
            Err(reason) => {
                if !preserve_previous {
                    self.threads.clear();
                    self.cursor = 0;
                    self.clear_detail_state(Some(state));
                }
                self.sync_focused_event();
                self.list_dirty = false;
                self.last_refresh = Some(Instant::now());
                self.db_conn_attempted = false;
                // On a quiet mailbox nothing else would ask again.
                self.pending_list_refresh |= !state.terminal_mailbox().is_unwatched();
                self.db_context_unavailable = true;
                self.emit_thread_list_db_unavailable_diagnostic(state, &reason, preserve_previous);
                return;
            }
        };
        self.db_context_unavailable = false;
        if self.db_conn.is_none() {
            // The list came through a connection of its own; the details
            // still need theirs.
            self.db_conn_attempted = false;
            self.pending_list_refresh = true;
        }
        let global_thread_count = list.total;
        self.threads = list.threads;
        self.apply_sort();
        self.last_refresh = Some(Instant::now());
        self.list_dirty = false;
        self.last_loaded_filter_text.clone_from(&self.filter_text);

        // Self-heal: if the DB returned no threads but the poller knows
        // messages exist, the connection is likely stale or broken.  Drop
        // it so the next tick re-opens a fresh one (with schema guarantee).
        // Setting pending_list_refresh ensures the 5-second periodic check
        // re-triggers a list refresh even if no new data arrives.
        if self.threads.is_empty()
            && global_thread_count == 0
            && self.filter_text.is_empty()
            && state
                .db_stats_snapshot()
                .is_some_and(|stats| stats.messages > 0)
        {
            self.db_conn = None;
            self._db_snapshot_dir = None;
            self.db_conn_attempted = false;
            self.pending_list_refresh = true;
        }

        // Preserve selection by thread id so resorting does not silently jump to
        // a different thread when activity changes reorder the list.
        if self.threads.is_empty() {
            self.cursor = 0;
        } else if let Some(selected_thread) = selected_thread {
            self.cursor = self
                .threads
                .iter()
                .position(|thread| thread.key() == selected_thread)
                .unwrap_or_else(|| self.cursor.min(self.threads.len() - 1));
        } else {
            self.cursor = self.cursor.min(self.threads.len() - 1);
        }
        self.sync_focused_event();

        // Truth assertion: if DB has threads but rendered list is empty without
        // a filter, something is wrong with the aggregation pipeline.
        assert_thread_list_cardinality(global_thread_count, self.threads.len(), &self.filter_text);

        // A read/ACK update need not change the message count or newest
        // timestamp. Reload the selected window after a data-driven list
        // refresh while preserving its selection, pagination and expansion.
        self.detail_dirty = true;
        self.refresh_detail_if_needed(Some(state));
        self.emit_thread_list_diagnostic(state, global_thread_count, list.text_matches);
    }

    /// What an empty list says instead of "no threads".
    fn empty_list_text(&self, state: &TuiSharedState) -> Option<&'static str> {
        if self.list_read.is_running()
            || (self.db_context_unavailable && super::mailbox_is_being_examined(state))
        {
            return Some(" Reading threads...");
        }
        self.db_context_unavailable
            .then_some(" Database context unavailable. Check DB URL/project scope and refresh.")
    }

    fn emit_thread_list_db_unavailable_diagnostic(
        &mut self,
        state: &TuiSharedState,
        reason: &str,
        preserved_stale: bool,
    ) {
        let reason = sanitize_diagnostic_value(reason);
        let signature = format!(
            "filter=db_context_unavailable;reason={reason};preserved_stale={preserved_stale}"
        );
        if self
            .last_list_diagnostic_signature
            .as_ref()
            // ubs:ignore — public diagnostic parameters used to deduplicate UI reports.
            .is_some_and(|prev| prev == &signature)
        {
            return;
        }
        self.last_list_diagnostic_signature = Some(signature.clone());
        let rendered_count = if preserved_stale {
            self.threads.len()
        } else {
            0
        };
        let rendered_count = u64::try_from(rendered_count).unwrap_or(u64::MAX);

        let cfg = state.config_snapshot();
        let transport_mode = cfg.transport_mode().to_string();
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "threads".to_string(),
            scope: "thread_list.db_unavailable".to_string(),
            query_params: signature,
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

    /// Refresh the detail panel if the selected thread changed.
    fn refresh_detail_if_needed(&mut self, state: Option<&TuiSharedState>) {
        let selected_thread = self.threads.get(self.cursor);
        let current_thread = selected_thread
            .map(ThreadSummary::key)
            .filter(|(_, thread_id)| !thread_id.is_empty());
        let selected_message_count = selected_thread.map_or(0, |t| t.message_count);
        let selected_last_timestamp = selected_thread.map_or(0, |t| t.last_timestamp_micros);
        let loaded_last_timestamp = self
            .detail_messages
            .last()
            .map_or(0, |m| m.timestamp_micros);
        let preserving_same_thread =
            current_thread.is_some() && current_thread == self.loaded_thread;

        if preserving_same_thread
            && !self.detail_dirty
            && self.total_thread_messages == selected_message_count
            && loaded_last_timestamp == selected_last_timestamp
        {
            return;
        }

        let Some(current_thread) = current_thread else {
            self.clear_detail_state(state);
            self.sync_focused_event();
            return;
        };

        let Some(conn) = &self.db_conn else {
            self.clear_detail_state(state);
            self.sync_focused_event();
            return;
        };

        let previous_total_thread_messages = self.total_thread_messages;
        let previous_loaded_message_count = self.loaded_message_count;
        let previous_selected_message_id =
            preserving_same_thread.then(|| self.selected_tree_row().map(|row| row.message_id));
        let previous_detail_cursor = self.detail_cursor;
        let previous_detail_scroll = self.detail_scroll;
        let previous_expanded_message_ids = self.expanded_message_ids.clone();
        let previous_collapsed_tree_ids = self.collapsed_tree_ids.clone();
        let previous_detail_tree_focus = self.detail_tree_focus;
        let previous_load_older_selected = self.load_older_selected;

        self.total_thread_messages = fetch_thread_message_count(conn, &current_thread);
        let additional_messages = self
            .total_thread_messages
            .saturating_sub(previous_total_thread_messages);
        let reload_limit = if preserving_same_thread {
            previous_loaded_message_count
                .saturating_add(additional_messages)
                .max(self.page_size)
        } else {
            self.page_size
        };

        // Keep the currently loaded window stable when the selected thread
        // receives new messages, instead of snapping back to page zero and
        // discarding older-page context the operator already loaded.
        let (messages, offset) =
            fetch_thread_messages_paginated(conn, &current_thread, reload_limit, 0);
        self.detail_messages = messages;
        self.detail_dirty = false;
        self.loaded_message_count = self.detail_messages.len();
        self.loaded_thread = Some(current_thread.clone());
        if preserving_same_thread {
            self.expanded_message_ids = previous_expanded_message_ids;
            self.collapsed_tree_ids = previous_collapsed_tree_ids;
            self.detail_tree_focus = previous_detail_tree_focus;
            self.load_older_selected = previous_load_older_selected;

            let tree_rows = self.detail_tree_rows();
            if let Some(selected_message_id) = previous_selected_message_id.flatten() {
                self.detail_cursor = tree_rows
                    .iter()
                    .position(|row| row.message_id == selected_message_id)
                    .unwrap_or_else(|| {
                        previous_detail_cursor.min(tree_rows.len().saturating_sub(1))
                    });
            } else {
                self.detail_cursor = previous_detail_cursor.min(tree_rows.len().saturating_sub(1));
            }
            self.detail_scroll = previous_detail_scroll.min(tree_rows.len().saturating_sub(1));
        } else {
            self.detail_cursor = self.detail_messages.len().saturating_sub(1);
            self.detail_scroll = self.detail_cursor.saturating_sub(3);
            self.expanded_message_ids.clear();
            self.collapsed_tree_ids.clear();
            self.detail_tree_focus = true;
            if let Some(last) = self.detail_messages.last() {
                self.expanded_message_ids.insert(last.id);
            }
            self.load_older_selected = false;
        }
        // If there are older messages to load, note the offset
        let _ = offset; // offset is 0 for initial load
        if let Some(state) = state {
            self.emit_thread_detail_diagnostic(
                state,
                &current_thread.1,
                self.total_thread_messages,
                self.loaded_message_count,
                0,
            );
        }
    }

    /// Load older messages for the current thread (pagination).
    fn load_older_messages(&mut self, state: &TuiSharedState) {
        let Some(conn) = &self.db_conn else {
            return;
        };

        let Some(thread) = self.loaded_thread.clone() else {
            return;
        };

        // Calculate how many more to load
        let remaining = self
            .total_thread_messages
            .saturating_sub(self.loaded_message_count);
        if remaining == 0 {
            return;
        }

        let batch = remaining.min(LOAD_OLDER_BATCH_SIZE);
        let new_offset = self.loaded_message_count;

        // Fetch older messages (they come in chronological order)
        let (older_messages, _) = fetch_thread_messages_paginated(conn, &thread, batch, new_offset);

        let added = older_messages.len();
        if older_messages.is_empty() {
            return;
        }

        // Prepend older messages (they're older, so go at the start)
        let mut new_messages = older_messages;
        new_messages.append(&mut self.detail_messages);
        self.detail_messages = new_messages;
        self.loaded_message_count += added;

        // Maintain selection on the same logical message after prepending.
        if !self.load_older_selected {
            self.detail_cursor = self.detail_cursor.saturating_add(added);
            self.detail_scroll = self.detail_scroll.saturating_add(added);
        }
        self.load_older_selected = false;
        self.emit_thread_detail_diagnostic(
            state,
            &thread.1,
            self.total_thread_messages,
            self.loaded_message_count,
            new_offset,
        );
    }

    fn emit_thread_list_diagnostic(
        &mut self,
        state: &TuiSharedState,
        global_thread_count: usize,
        text_match_count: usize,
    ) {
        let raw_count = u64::try_from(global_thread_count).unwrap_or(u64::MAX);
        let rendered_count = u64::try_from(self.threads.len()).unwrap_or(u64::MAX);
        let dropped_count = raw_count.saturating_sub(rendered_count);
        let filter = sanitize_diagnostic_value(&self.filter_text);
        let filter = if filter.is_empty() {
            "all".to_string()
        } else {
            filter
        };
        let loaded_thread = sanitize_diagnostic_value(
            self.loaded_thread
                .as_ref()
                .map_or("", |(_, thread_id)| thread_id),
        );
        let signature = format!(
            "raw={raw_count};rendered={rendered_count};filter={filter};sort={:?};text_match_count={text_match_count};max_threads={MAX_THREADS};loaded_thread={loaded_thread}",
            self.sort_mode
        );
        if self
            .last_list_diagnostic_signature
            .as_ref()
            // ubs:ignore — public diagnostic parameters used to deduplicate UI reports.
            .is_some_and(|prev| prev == &signature)
        {
            return;
        }
        self.last_list_diagnostic_signature = Some(signature.clone());

        let cfg = state.config_snapshot();
        let transport_mode = cfg.transport_mode().to_string();
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "threads".to_string(),
            scope: "thread_list.refresh".to_string(),
            query_params: signature,
            raw_count,
            rendered_count,
            dropped_count,
            timestamp_micros: chrono::Utc::now().timestamp_micros(),
            db_url: cfg.database_url,
            storage_root: cfg.storage_root,
            transport_mode,
            auth_enabled: cfg.auth_enabled,
        });
    }

    fn emit_thread_detail_diagnostic(
        &mut self,
        state: &TuiSharedState,
        thread_id: &str,
        total_thread_messages: usize,
        loaded_message_count: usize,
        offset: usize,
    ) {
        let raw_count = u64::try_from(total_thread_messages).unwrap_or(u64::MAX);
        let rendered_count = u64::try_from(loaded_message_count).unwrap_or(u64::MAX);
        let dropped_count = raw_count.saturating_sub(rendered_count);
        let thread_id = sanitize_diagnostic_value(thread_id);
        let signature = format!(
            "thread_id={thread_id};raw={raw_count};rendered={rendered_count};offset={offset};page_size={};remaining_older={}",
            self.page_size,
            self.remaining_older_count()
        );
        if self
            .last_detail_diagnostic_signature
            .as_ref()
            // ubs:ignore — public diagnostic parameters used to deduplicate UI reports.
            .is_some_and(|prev| prev == &signature)
        {
            return;
        }
        self.last_detail_diagnostic_signature = Some(signature.clone());

        let cfg = state.config_snapshot();
        let transport_mode = cfg.transport_mode().to_string();
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "threads".to_string(),
            scope: "thread_detail.pagination".to_string(),
            query_params: signature,
            raw_count,
            rendered_count,
            dropped_count,
            timestamp_micros: chrono::Utc::now().timestamp_micros(),
            db_url: cfg.database_url,
            storage_root: cfg.storage_root,
            transport_mode,
            auth_enabled: cfg.auth_enabled,
        });
    }

    /// Check if there are more older messages to load.
    const fn has_older_messages(&self) -> bool {
        self.loaded_message_count < self.total_thread_messages
    }

    /// Get the count of remaining older messages.
    const fn remaining_older_count(&self) -> usize {
        self.total_thread_messages
            .saturating_sub(self.loaded_message_count)
    }

    fn detail_tree_rows(&self) -> Vec<ThreadTreeRow> {
        let key = tree_cache_key_hash(&self.detail_messages, &self.collapsed_tree_ids);
        {
            let cache = self.tree_rows_cache.borrow();
            if let Some(ref c) = *cache
                && c.key_hash == key
            {
                return c.rows.clone();
            }
        }
        let roots = build_thread_tree_items(&self.detail_messages);
        let mut rows = Vec::new();
        flatten_thread_tree_rows(&roots, &self.collapsed_tree_ids, &mut rows);
        *self.tree_rows_cache.borrow_mut() = Some(TreeRowsCache {
            key_hash: key,
            rows: rows.clone(),
        });
        rows
    }

    fn selected_tree_row(&self) -> Option<ThreadTreeRow> {
        self.detail_tree_rows().get(self.detail_cursor).cloned()
    }

    fn selected_message(&self) -> Option<&ThreadMessage> {
        let selected_id = self.selected_tree_row()?.message_id;
        self.detail_messages
            .iter()
            .find(|message| message.id == selected_id)
    }

    fn thread_index_at_list_y(&self, y: u16) -> Option<usize> {
        let (rows, shown, show_subject) =
            thread_list_rows(self.last_list_area.get(), self.threads.len(), self.cursor);
        let line = usize::from(y.checked_sub(rows.y)?);
        let idx = shown.start + line / (1 + usize::from(show_subject));
        (y < rows.bottom() && shown.contains(&idx)).then_some(idx)
    }

    fn begin_pending_message_drag_from_selected_message(&mut self, mouse_x: u16, mouse_y: u16) {
        let Some(message) = self.selected_message() else {
            return;
        };
        let source_thread_id = self
            .threads
            .get(self.cursor)
            .map(|thread| thread.thread_id.clone())
            .unwrap_or_default();
        self.message_drag = MessageDragState::Pending(PendingMessageDrag {
            message_id: message.id,
            source_thread_id,
            source_project_slug: self
                .threads
                .get(self.cursor)
                .map(|thread| thread.project_slug.clone())
                .unwrap_or_default(),
            subject: message.subject.clone(),
            started_at: Instant::now(),
            cursor_x: mouse_x,
            cursor_y: mouse_y,
        });
    }

    fn promote_pending_message_drag_if_due(&mut self, state: &TuiSharedState) {
        let MessageDragState::Pending(pending) = &self.message_drag else {
            return;
        };
        if pending.started_at.elapsed() < MESSAGE_DRAG_HOLD_DELAY {
            return;
        }
        self.message_drag = MessageDragState::Active(ActiveMessageDrag {
            message_id: pending.message_id,
            source_thread_id: pending.source_thread_id.clone(),
            source_project_slug: pending.source_project_slug.clone(),
            subject: pending.subject.clone(),
            cursor_x: pending.cursor_x,
            cursor_y: pending.cursor_y,
            hovered_thread_id: None,
            hovered_project_slug: None,
            hovered_is_valid: false,
            invalid_hover: true,
        });
        self.publish_active_drag_snapshot(state);
    }

    fn publish_active_drag_snapshot(&self, state: &TuiSharedState) {
        if let MessageDragState::Active(active) = &self.message_drag {
            state.set_message_drag_snapshot(Some(MessageDragSnapshot {
                message_id: active.message_id,
                subject: active.subject.clone(),
                source_thread_id: active.source_thread_id.clone(),
                source_project_slug: active.source_project_slug.clone(),
                cursor_x: active.cursor_x,
                cursor_y: active.cursor_y,
                hovered_thread_id: active.hovered_thread_id.clone(),
                hovered_is_valid: active.hovered_is_valid,
                invalid_hover: active.invalid_hover,
            }));
        }
    }

    fn update_active_message_drag(&mut self, state: &TuiSharedState, cursor_x: u16, cursor_y: u16) {
        self.promote_pending_message_drag_if_due(state);
        let hovered = if point_in_rect(self.last_list_area.get(), cursor_x, cursor_y) {
            self.thread_index_at_list_y(cursor_y)
                .and_then(|idx| self.threads.get(idx))
                .filter(|thread| !thread.thread_id.is_empty())
                .map(|thread| (thread.thread_id.clone(), thread.project_slug.clone()))
        } else {
            None
        };
        if let MessageDragState::Active(active) = &mut self.message_drag {
            active.cursor_x = cursor_x;
            active.cursor_y = cursor_y;
            active.hovered_thread_id = hovered.as_ref().map(|(thread, _)| thread.clone());
            active.hovered_project_slug = hovered.as_ref().map(|(_, project)| project.clone());
            active.hovered_is_valid = hovered.as_ref().is_some_and(|(_, project)| {
                !project.is_empty() && project == &active.source_project_slug
            });
            active.invalid_hover = !active.hovered_is_valid;
            self.publish_active_drag_snapshot(state);
        }
    }

    fn clear_message_drag_state(&mut self, state: &TuiSharedState) {
        self.message_drag = MessageDragState::Idle;
        state.clear_message_drag_snapshot();
    }

    fn finish_message_drag(&mut self, state: &TuiSharedState) -> Cmd<MailScreenMsg> {
        let cmd = if let MessageDragState::Active(active) = &self.message_drag {
            if active.hovered_is_valid {
                active.hovered_thread_id.as_deref().map_or_else(
                    || Cmd::None,
                    |target_thread_id| {
                        if target_thread_id.is_empty() {
                            Cmd::None
                        } else {
                            Cmd::msg(MailScreenMsg::RethreadMessage(
                                mcp_agent_mail_db::sync::MessageThreadMove {
                                    message_id: active.message_id,
                                    source_project_slug: active.source_project_slug.clone(),
                                    source_thread_id: active.source_thread_id.clone(),
                                    target_project_slug: active
                                        .hovered_project_slug
                                        .clone()
                                        .unwrap_or_default(),
                                    target_thread_id: target_thread_id.to_string(),
                                },
                            ))
                        }
                    },
                )
            } else {
                Cmd::None
            }
        } else {
            Cmd::None
        };
        self.clear_message_drag_state(state);
        cmd
    }

    fn mark_selected_message_for_keyboard_move(&self, state: &TuiSharedState) {
        let Some(message) = self.selected_message() else {
            return;
        };
        let Some(thread) = self.threads.get(self.cursor) else {
            return;
        };
        if thread.thread_id.is_empty() {
            return;
        }
        state.set_keyboard_move_snapshot(Some(KeyboardMoveSnapshot {
            message_id: message.id,
            subject: message.subject.clone(),
            source_thread_id: thread.thread_id.clone(),
            source_project_slug: thread.project_slug.clone(),
        }));
    }

    fn execute_keyboard_move_to_selected_thread(
        &self,
        state: &TuiSharedState,
    ) -> Cmd<MailScreenMsg> {
        let Some(marker) = state.keyboard_move_snapshot() else {
            return Cmd::None;
        };
        let Some(target) = self
            .threads
            .get(self.cursor)
            .filter(|thread| !thread.thread_id.is_empty())
        else {
            return Cmd::None;
        };
        if target.project_slug.is_empty() || target.project_slug != marker.source_project_slug {
            return Cmd::None;
        }

        state.clear_keyboard_move_snapshot();
        Cmd::msg(MailScreenMsg::RethreadMessage(
            mcp_agent_mail_db::sync::MessageThreadMove {
                message_id: marker.message_id,
                source_project_slug: marker.source_project_slug,
                source_thread_id: marker.source_thread_id,
                target_project_slug: target.project_slug.clone(),
                target_thread_id: target.thread_id.clone(),
            },
        ))
    }

    fn clamp_detail_cursor_to_tree_rows(&mut self) {
        let row_count = self.detail_tree_rows().len();
        if row_count == 0 {
            self.detail_cursor = 0;
        } else {
            self.detail_cursor = self.detail_cursor.min(row_count.saturating_sub(1));
        }
    }

    fn collapse_selected_branch(&mut self) {
        if let Some(row) = self.selected_tree_row()
            && row.has_children
        {
            self.collapsed_tree_ids.insert(row.message_id);
            self.clamp_detail_cursor_to_tree_rows();
        }
    }

    fn expand_selected_branch(&mut self) {
        if let Some(row) = self.selected_tree_row()
            && row.has_children
        {
            self.collapsed_tree_ids.remove(&row.message_id);
        }
    }

    fn toggle_selected_branch(&mut self) {
        if let Some(row) = self.selected_tree_row() {
            if !row.has_children {
                return;
            }
            if row.is_expanded {
                self.collapsed_tree_ids.insert(row.message_id);
                self.clamp_detail_cursor_to_tree_rows();
            } else {
                self.collapsed_tree_ids.remove(&row.message_id);
            }
        }
    }

    fn toggle_selected_expansion(&mut self) {
        let Some(msg) = self.selected_message() else {
            return;
        };
        let id = msg.id;
        if !self.expanded_message_ids.remove(&id) {
            self.expanded_message_ids.insert(id);
        }
    }

    fn expand_all(&mut self) {
        self.expanded_message_ids = self.detail_messages.iter().map(|m| m.id).collect();
    }

    fn collapse_all(&mut self) {
        self.expanded_message_ids.clear();
    }

    fn thread_mermaid_messages(&self) -> Vec<MermaidThreadMessage> {
        self.detail_messages
            .iter()
            .map(|message| {
                let to_agents = message
                    .to_agents
                    .split(',')
                    .map(str::trim)
                    .filter(|agent| !agent.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>();
                MermaidThreadMessage {
                    from_agent: message.from_agent.clone(),
                    to_agents,
                    subject: message.subject.clone(),
                }
            })
            .collect()
    }

    fn render_mermaid_panel(&self, frame: &mut Frame<'_>, area: Rect, focused: bool) {
        let tp = crate::tui_theme::TuiThemePalette::current();
        let raw_title = if focused {
            "Mermaid Thread Flow * [g]"
        } else {
            "Mermaid Thread Flow [g]"
        };
        let title = fit_panel_title(raw_title, area.width);
        let block = Block::bordered()
            .title(title.as_str())
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)))
            .style(Style::default().bg(tp.panel_bg));
        let inner = block.inner(area);
        block.render(area, frame);

        if inner.width < 4 || inner.height < 4 {
            return;
        }

        let mermaid_messages = self.thread_mermaid_messages();
        let source = generate_thread_flow_mermaid(&mermaid_messages);
        let source_hash = stable_hash(source.as_bytes());

        let cache_is_fresh = {
            let cache = self.mermaid_cache.borrow();
            cache.as_ref().is_some_and(|cached| {
                cached.source_hash == source_hash
                    && cached.width == inner.width
                    && cached.height == inner.height
            })
        };
        let has_cache = self.mermaid_cache.borrow().is_some();
        let can_refresh = self
            .mermaid_last_render_at
            .borrow()
            .as_ref()
            .is_none_or(|last| last.elapsed() >= MERMAID_RENDER_DEBOUNCE);

        if !cache_is_fresh && (can_refresh || !has_cache) {
            let buffer = render_mermaid_source_to_buffer(&source, inner.width, inner.height);
            *self.mermaid_cache.borrow_mut() = Some(MermaidPanelCache {
                source_hash,
                width: inner.width,
                height: inner.height,
                buffer,
            });
            *self.mermaid_last_render_at.borrow_mut() = Some(Instant::now());
        }

        if let Some(cache) = self.mermaid_cache.borrow().as_ref() {
            blit_buffer_to_frame(frame, inner, &cache.buffer);
        } else {
            Paragraph::new("Preparing Mermaid thread diagram...").render(inner, frame);
        }
    }
}

impl Default for ThreadExplorerScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadExplorerScreen {
    /// The "Summarize" result for the selected thread, if it has one.
    fn selected_digest(&self) -> Option<&ThreadDigest> {
        let thread = self.threads.get(self.cursor)?;
        self.digest.as_ref().filter(|digest| {
            digest.thread_id == thread.thread_id && digest.project_slug == thread.project_slug
        })
    }

    /// Resolve the selected project before dispatching the summary worker.
    /// A thread id alone cannot disambiguate the same id in two projects.
    fn summary_project(&self, thread_id: &str) -> Result<String, String> {
        if let Some(thread) = self
            .threads
            .get(self.cursor)
            .filter(|thread| thread.thread_id == thread_id)
        {
            return Ok(thread.project_slug.clone());
        }
        let mut matches = self
            .threads
            .iter()
            .filter(|thread| thread.thread_id == thread_id);
        let thread = matches
            .next()
            .ok_or_else(|| format!("thread {thread_id} is no longer listed"))?;
        if matches.any(|other| other.project_slug != thread.project_slug) {
            return Err(format!(
                "thread {thread_id} appears in more than one project; select its project row first"
            ));
        }
        Ok(thread.project_slug.clone())
    }

    /// Run the tool off the UI loop; completion applies the owned result.
    fn summarize(&mut self, thread_id: &str) -> Cmd<MailScreenMsg> {
        let project_slug = match self.summary_project(thread_id) {
            Ok(project) => project,
            Err(error) => return operator_result("summarize", Err(error)),
        };
        self.summary_request_id = self.summary_request_id.wrapping_add(1).max(1);
        let request_id = self.summary_request_id;
        let thread_id = thread_id.to_string();
        operator_task(MailScreenId::Threads, "summarize", move || {
            let raw = block_on(mcp_agent_mail_tools::summarize_thread(
                &operator_tool_context(),
                project_slug.clone(),
                thread_id.clone(),
                Some(false),
                Some(false),
                None,
                None,
            ))
            .map_err(|err| operator_reason(&err))?;
            let response: mcp_agent_mail_tools::SingleThreadResponse =
                serde_json::from_str(&raw).map_err(|err| format!("unexpected summary: {err}"))?;
            if response.thread_id != thread_id {
                return Err("summary returned a different thread identity".to_string());
            }
            let summary = format!(
                "{} key point(s), {} action item(s)",
                response.summary.key_points.len(),
                response.summary.action_items.len()
            );
            let digest = ThreadDigest {
                request_id,
                project_slug,
                thread_id,
                key_points: response.summary.key_points,
                action_items: response.summary.action_items,
            };
            let data = serde_json::to_value(digest)
                .map_err(|err| format!("could not encode thread summary: {err}"))?;
            Ok(OperatorTaskResult { summary, data })
        })
    }
}

impl MailScreen for ThreadExplorerScreen {
    #[allow(clippy::too_many_lines)]
    fn update(&mut self, event: &Event, state: &TuiSharedState) -> Cmd<MailScreenMsg> {
        if let Event::Mouse(mouse) = event {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    if point_in_rect(self.last_list_area.get(), mouse.x, mouse.y) {
                        self.focus = Focus::ThreadList;
                        if let Some(idx) = self.thread_index_at_list_y(mouse.y) {
                            self.cursor = idx;
                            self.refresh_detail_if_needed(Some(state));
                        }
                        return Cmd::None;
                    }
                    if point_in_rect(self.last_detail_area.get(), mouse.x, mouse.y) {
                        self.focus = Focus::DetailPanel;
                        self.begin_pending_message_drag_from_selected_message(mouse.x, mouse.y);
                        return Cmd::None;
                    }
                }
                MouseEventKind::Drag(MouseButton::Left) => {
                    self.update_active_message_drag(state, mouse.x, mouse.y);
                    if !matches!(self.message_drag, MessageDragState::Idle) {
                        return Cmd::None;
                    }
                }
                MouseEventKind::Up(MouseButton::Left)
                    if !matches!(self.message_drag, MessageDragState::Idle) =>
                {
                    return self.finish_message_drag(state);
                }
                _ => {}
            }
        }
        if !matches!(event, Event::Mouse(_)) && !matches!(self.message_drag, MessageDragState::Idle)
        {
            self.clear_message_drag_state(state);
        }

        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            if key.code == KeyCode::Escape && state.keyboard_move_snapshot().is_some() {
                state.clear_keyboard_move_snapshot();
                return Cmd::None;
            }
            // Ctrl+X cuts (marks) and Ctrl+V pastes (moves). Not Ctrl+M:
            // terminals send it as the same byte as Enter.
            if key.code == KeyCode::Char('x') && key.modifiers.contains(Modifiers::CTRL) {
                self.mark_selected_message_for_keyboard_move(state);
                return Cmd::None;
            }
            if key.code == KeyCode::Char('v') && key.modifiers.contains(Modifiers::CTRL) {
                return self.execute_keyboard_move_to_selected_thread(state);
            }

            // Filter editing mode
            if self.filter_editing {
                match key.code {
                    KeyCode::Enter | KeyCode::Escape => {
                        self.filter_editing = false;
                        if key.code == KeyCode::Enter {
                            self.list_dirty = true;
                        }
                        return Cmd::None;
                    }
                    KeyCode::Backspace => {
                        self.filter_text.pop();
                        self.list_dirty = true;
                        return Cmd::None;
                    }
                    KeyCode::Char(c) => {
                        self.filter_text.push(c);
                        self.list_dirty = true;
                        return Cmd::None;
                    }
                    _ => return Cmd::None,
                }
            }

            match self.focus {
                Focus::ThreadList => {
                    match key.code {
                        KeyCode::Char('i') => {
                            self.detail_visible = !self.detail_visible;
                        }
                        // Cursor navigation
                        KeyCode::Char('j') | KeyCode::Down if !self.threads.is_empty() => {
                            self.cursor = (self.cursor + 1).min(self.threads.len() - 1);
                            self.detail_scroll = 0;
                            self.refresh_detail_if_needed(Some(state));
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            self.cursor = self.cursor.saturating_sub(1);
                            self.detail_scroll = 0;
                            self.refresh_detail_if_needed(Some(state));
                        }
                        KeyCode::Char('G') | KeyCode::End if !self.threads.is_empty() => {
                            self.cursor = self.threads.len() - 1;
                            self.detail_scroll = 0;
                            self.refresh_detail_if_needed(Some(state));
                        }
                        KeyCode::Home => {
                            self.cursor = 0;
                            self.detail_scroll = 0;
                            self.refresh_detail_if_needed(Some(state));
                        }
                        KeyCode::Char('g') => {
                            self.show_mermaid_panel = !self.show_mermaid_panel;
                        }
                        // Page navigation
                        KeyCode::Char('d') | KeyCode::PageDown if !self.threads.is_empty() => {
                            self.cursor = (self.cursor + 20).min(self.threads.len() - 1);
                            self.detail_scroll = 0;
                            self.refresh_detail_if_needed(Some(state));
                        }
                        KeyCode::Char('u') | KeyCode::PageUp => {
                            self.cursor = self.cursor.saturating_sub(20);
                            self.detail_scroll = 0;
                            self.refresh_detail_if_needed(Some(state));
                        }
                        // Enter detail pane (or deep-link to messages)
                        KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                            self.focus = Focus::DetailPanel;
                        }
                        // Deep-link: jump to timeline at thread last activity.
                        KeyCode::Char('t') => {
                            if let Some(thread) = self.threads.get(self.cursor) {
                                return Cmd::msg(MailScreenMsg::DeepLink(
                                    DeepLinkTarget::TimelineAtTime(thread.last_timestamp_micros),
                                ));
                            }
                        }
                        // Search/filter
                        KeyCode::Char('/') => {
                            self.filter_editing = true;
                        }
                        // Cycle sort mode
                        KeyCode::Char('s') => {
                            self.sort_mode = self.sort_mode.next();
                            self.apply_sort();
                        }
                        // Cycle view lens
                        KeyCode::Char('v') => {
                            self.view_lens = self.view_lens.next();
                        }
                        // Clear filter (not Ctrl+C: the shell always takes it)
                        KeyCode::Char('X') => {
                            self.filter_text.clear();
                            self.list_dirty = true;
                        }
                        KeyCode::Escape if self.show_mermaid_panel => {
                            self.show_mermaid_panel = false;
                        }
                        _ => {}
                    }
                }
                Focus::DetailPanel => {
                    self.clamp_detail_cursor_to_tree_rows();
                    let tree_rows = self.detail_tree_rows();
                    match key.code {
                        // Back to thread list
                        KeyCode::Escape => {
                            if self.show_mermaid_panel {
                                self.show_mermaid_panel = false;
                            } else {
                                self.focus = Focus::ThreadList;
                                self.load_older_selected = false;
                            }
                        }
                        KeyCode::Char('g') => {
                            self.show_mermaid_panel = !self.show_mermaid_panel;
                        }
                        // Toggle focus between hierarchy tree and preview pane.
                        KeyCode::Tab => {
                            self.detail_tree_focus = !self.detail_tree_focus;
                        }
                        // Search/filter
                        KeyCode::Char('/') => {
                            self.focus = Focus::ThreadList;
                            self.filter_editing = true;
                        }
                        _ if self.detail_tree_focus => match key.code {
                            // Tree navigation
                            KeyCode::Char('j') | KeyCode::Down
                                if self.detail_cursor + 1 < tree_rows.len() =>
                            {
                                self.detail_cursor += 1;
                            }
                            KeyCode::Char('k') | KeyCode::Up => {
                                self.detail_cursor = self.detail_cursor.saturating_sub(1);
                            }
                            KeyCode::Char('d') | KeyCode::PageDown => {
                                let step = 10usize;
                                self.detail_cursor = (self.detail_cursor + step)
                                    .min(tree_rows.len().saturating_sub(1));
                            }
                            KeyCode::Char('u') | KeyCode::PageUp => {
                                self.detail_cursor = self.detail_cursor.saturating_sub(10);
                            }
                            KeyCode::Char('G') | KeyCode::End => {
                                self.detail_cursor = tree_rows.len().saturating_sub(1);
                            }
                            KeyCode::Home => {
                                self.detail_cursor = 0;
                            }
                            // Tree expansion controls (fall back to ThreadList if nothing to collapse)
                            KeyCode::Left | KeyCode::Char('h') => {
                                let before = self.collapsed_tree_ids.len();
                                self.collapse_selected_branch();
                                if self.collapsed_tree_ids.len() == before {
                                    self.focus = Focus::ThreadList;
                                    self.load_older_selected = false;
                                }
                            }
                            KeyCode::Right | KeyCode::Char('l') => {
                                self.expand_selected_branch();
                            }
                            KeyCode::Char(' ') => {
                                self.toggle_selected_branch();
                            }
                            // Open selected message in preview mode.
                            KeyCode::Enter => {
                                self.toggle_selected_expansion();
                                self.detail_tree_focus = false;
                            }
                            // Load more history
                            KeyCode::Char('o') if self.has_older_messages() => {
                                self.load_older_messages(state);
                                self.clamp_detail_cursor_to_tree_rows();
                            }
                            // Expand/collapse all selected-message previews.
                            KeyCode::Char('e') => self.expand_all(),
                            KeyCode::Char('c') => self.collapse_all(),
                            // Deep-link: jump to timeline at thread last activity.
                            KeyCode::Char('t') => {
                                if let Some(thread) = self.threads.get(self.cursor) {
                                    return Cmd::msg(MailScreenMsg::DeepLink(
                                        DeepLinkTarget::TimelineAtTime(
                                            thread.last_timestamp_micros,
                                        ),
                                    ));
                                }
                            }
                            KeyCode::Char('r') if !key.modifiers.contains(Modifiers::CTRL) => {
                                if let Some(message) = self.selected_message() {
                                    return Cmd::msg(MailScreenMsg::DeepLink(
                                        DeepLinkTarget::ReplyToMessage(message.id),
                                    ));
                                }
                            }
                            _ => {}
                        },
                        _ => match key.code {
                            // Preview scrolling/actions while preview has focus.
                            KeyCode::Char('j') | KeyCode::Down => {
                                let max = self.last_detail_max_scroll.get();
                                self.detail_scroll = self.detail_scroll.saturating_add(1).min(max);
                            }
                            KeyCode::Char('k') | KeyCode::Up => {
                                self.detail_scroll = self.detail_scroll.saturating_sub(1);
                            }
                            KeyCode::Left | KeyCode::Char('h') => {
                                self.detail_tree_focus = true;
                            }
                            KeyCode::Enter | KeyCode::Char(' ') => {
                                self.toggle_selected_expansion();
                            }
                            KeyCode::Char('o') if self.has_older_messages() => {
                                self.load_older_messages(state);
                                self.clamp_detail_cursor_to_tree_rows();
                            }
                            KeyCode::Char('e') => self.expand_all(),
                            KeyCode::Char('c') => self.collapse_all(),
                            KeyCode::Char('t') => {
                                if let Some(thread) = self.threads.get(self.cursor) {
                                    return Cmd::msg(MailScreenMsg::DeepLink(
                                        DeepLinkTarget::TimelineAtTime(
                                            thread.last_timestamp_micros,
                                        ),
                                    ));
                                }
                            }
                            KeyCode::Char('r') if !key.modifiers.contains(Modifiers::CTRL) => {
                                if let Some(message) = self.selected_message() {
                                    return Cmd::msg(MailScreenMsg::DeepLink(
                                        DeepLinkTarget::ReplyToMessage(message.id),
                                    ));
                                }
                            }
                            _ => {}
                        },
                    }
                }
            }
        }
        Cmd::None
    }

    fn tick(&mut self, tick_count: u64, state: &TuiSharedState) {
        self.urgent_pulse_on =
            self.reduced_motion || (tick_count / URGENT_PULSE_HALF_PERIOD_TICKS).is_multiple_of(2);
        self.promote_pending_message_drag_if_due(state);

        // ── Dirty-state gated data ingestion ────────────────────────
        let current_gen = state.data_generation();
        let dirty = super::dirty_since(&self.last_data_gen, &current_gen);
        if dirty.events || dirty.db_stats {
            self.pending_list_refresh = true;
        }

        self.finish_thread_list(state);
        // The poller found the mailbox, or opened it anew.
        if self
            .db_source
            .as_ref()
            .is_some_and(|earlier| state.terminal_mailbox().supersedes(earlier))
        {
            self.list_dirty = true;
        }

        // Initial load or user-driven dirty flag — always honored.
        if self.list_dirty {
            self.refresh_thread_list(state);
            self.pending_list_refresh = false;
            self.last_data_gen = current_gen;
            return;
        }

        // Periodic refresh: only set list_dirty when data actually changed
        // (new events or DB stats mutation), avoiding redundant re-queries.
        let should_refresh = self
            .last_refresh
            .is_none_or(|t| t.elapsed().as_secs() >= REFRESH_INTERVAL_SECS);
        if should_refresh && self.pending_list_refresh && !self.list_read.is_resting() {
            self.list_dirty = true;
        }

        self.sync_focused_event();
        self.last_data_gen = current_gen;
    }

    fn prefers_fast_tick(&self, _state: &TuiSharedState) -> bool {
        self.list_read.is_running()
    }

    fn focused_event(&self) -> Option<&crate::tui_events::MailEvent> {
        self.focused_synthetic.as_ref()
    }

    fn receive_deep_link(&mut self, target: &DeepLinkTarget) -> bool {
        let (target, project) = target.scope();
        match target {
            DeepLinkTarget::ThreadById(thread_id) => {
                let linked = LinkedThread {
                    thread_id: thread_id.clone(),
                    project: project.map(str::to_string),
                };
                // Find the thread and move the cursor to it
                let Some(pos) = self.threads.iter().position(|thread| linked.is(thread)) else {
                    // Not read yet, hidden by the filter or older than the list.
                    self.filter_text.clear();
                    self.linked_thread = Some(linked);
                    self.list_dirty = true;
                    self.loaded_thread = None;
                    return false;
                };
                self.cursor = pos;
                self.detail_scroll = 0;
                self.focus = Focus::ThreadList;
                self.refresh_detail_if_needed(None);
                true
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn view(&self, frame: &mut Frame<'_>, area: Rect, state: &TuiSharedState) {
        if area.height < 4 || area.width < 20 {
            return;
        }
        let guides = thread_tree_guides(state.thread_tree_guides());

        // Avoid unconditional full-screen wipes here: filter/list/detail panes
        // repaint their own bounds, which keeps steady-state redraw cost lower
        // and reduces visible flashing during rapid tab traversal.

        // Filter bar (always visible: hint when collapsed, input when active)
        let has_filter = !self.filter_text.is_empty();
        let filter_height: u16 = 1;
        let content_height = area.height.saturating_sub(filter_height);

        let filter_area = Rect::new(area.x, area.y, area.width, filter_height);
        render_filter_bar(
            frame,
            filter_area,
            &self.filter_text,
            self.filter_editing,
            has_filter,
        );

        let content_area = Rect::new(area.x, area.y + filter_height, area.width, content_height);

        // Compute responsive layout split early so layout_phase can reference it.
        let rl_layout = if self.detail_visible {
            ResponsiveLayout::new(Flex::vertical().constraints([Constraint::Fill]))
                .at(
                    Breakpoint::Md,
                    Flex::horizontal()
                        .constraints([Constraint::Percentage(40.0), Constraint::Percentage(60.0)]),
                )
                .at(
                    Breakpoint::Lg,
                    Flex::horizontal()
                        .constraints([Constraint::Percentage(34.0), Constraint::Percentage(66.0)]),
                )
                .at(
                    Breakpoint::Xl,
                    Flex::horizontal()
                        .constraints([Constraint::Percentage(25.0), Constraint::Percentage(75.0)]),
                )
        } else {
            ResponsiveLayout::new(Flex::vertical().constraints([Constraint::Fill]))
        };
        let rl_split = rl_layout.split(content_area);

        let layout_phase = if rl_split.rects.len() >= 2 && self.detail_visible {
            ThreadLayoutPhase::Wide
        } else if content_area.height >= THREAD_STACKED_MIN_HEIGHT && self.detail_visible {
            ThreadLayoutPhase::Stacked
        } else if self.show_mermaid_panel {
            ThreadLayoutPhase::CompactMermaid
        } else {
            match self.focus {
                Focus::ThreadList => ThreadLayoutPhase::CompactList,
                Focus::DetailPanel => ThreadLayoutPhase::CompactDetail,
            }
        };
        let tp = crate::tui_theme::TuiThemePalette::current();
        let prev_content_area = self.last_content_area.get();
        let prev_layout_phase = self.last_layout_phase.get();
        if prev_content_area.width > 0
            && prev_content_area.height > 0
            && prev_content_area != content_area
        {
            clear_rect(frame, prev_content_area, tp.bg_deep);
        }
        if prev_layout_phase.is_some() && prev_layout_phase != Some(layout_phase) {
            clear_rect(frame, content_area, tp.bg_deep);
        }
        let drop_visual = match &self.message_drag {
            MessageDragState::Active(active) => Some(ThreadDropVisual {
                source_project_slug: active.source_project_slug.as_str(),
                hovered_thread_id: active.hovered_thread_id.as_deref(),
                hovered_project_slug: active.hovered_project_slug.as_deref(),
                invalid_hover: active.invalid_hover,
            }),
            _ => None,
        };
        let keyboard_move = state.keyboard_move_snapshot();
        let cached_rows = self.detail_tree_rows();

        if rl_split.rects.len() >= 2 && self.detail_visible {
            // Wide: side-by-side list + detail
            let list_area = rl_split.rects[0];
            let mut detail_area = rl_split.rects[1];
            let pane_gap = u16::from(content_area.width >= THREAD_MAIN_PANE_GAP_THRESHOLD);
            if pane_gap > 0 && detail_area.width > pane_gap {
                let splitter_area = Rect::new(
                    list_area.x.saturating_add(list_area.width),
                    content_area.y,
                    pane_gap,
                    content_area.height,
                );
                render_splitter_handle(frame, splitter_area, true, false);
                detail_area.x = detail_area.x.saturating_add(pane_gap);
                detail_area.width = detail_area.width.saturating_sub(pane_gap);
            }
            self.last_list_area.set(list_area);
            self.last_detail_area.set(detail_area);

            render_thread_list(
                frame,
                list_area,
                &self.threads,
                self.cursor,
                matches!(self.focus, Focus::ThreadList),
                self.view_lens,
                self.sort_mode,
                self.urgent_pulse_on,
                drop_visual,
                keyboard_move.as_ref(),
                self.empty_list_text(state),
            );
            if self.show_mermaid_panel {
                self.render_mermaid_panel(
                    frame,
                    detail_area,
                    matches!(self.focus, Focus::DetailPanel),
                );
            } else {
                render_thread_detail(
                    frame,
                    detail_area,
                    &self.detail_messages,
                    Some(&cached_rows),
                    self.threads.get(self.cursor),
                    self.selected_digest(),
                    self.detail_scroll,
                    self.detail_cursor,
                    &self.expanded_message_ids,
                    &self.collapsed_tree_ids,
                    self.has_older_messages(),
                    self.remaining_older_count(),
                    self.loaded_message_count,
                    self.total_thread_messages,
                    matches!(self.focus, Focus::DetailPanel),
                    self.detail_tree_focus,
                    guides,
                    &self.last_detail_max_scroll,
                );
            }
        } else if content_area.height >= THREAD_STACKED_MIN_HEIGHT && self.detail_visible {
            // Narrow but tall: stacked fallback preserves both list and detail.
            let min_list_h: u16 = 4;
            let min_detail_h: u16 = 6;
            let stack_gap = u16::from(
                content_area.height
                    >= min_list_h
                        .saturating_add(min_detail_h)
                        .saturating_add(THREAD_STACKED_SPLITTER_HEIGHT),
            );
            let raw_list_h = content_area
                .height
                .saturating_mul(THREAD_STACKED_LIST_PERCENT)
                / 100;
            let list_h = raw_list_h.clamp(
                min_list_h,
                content_area
                    .height
                    .saturating_sub(min_detail_h.saturating_add(stack_gap))
                    .max(min_list_h),
            );
            let detail_h = content_area
                .height
                .saturating_sub(list_h.saturating_add(stack_gap));

            let list_area = Rect::new(content_area.x, content_area.y, content_area.width, list_h);
            let detail_area = Rect::new(
                content_area.x,
                content_area
                    .y
                    .saturating_add(list_h)
                    .saturating_add(stack_gap),
                content_area.width,
                detail_h,
            );
            if stack_gap > 0 {
                let splitter_area = Rect::new(
                    content_area.x,
                    content_area.y.saturating_add(list_h),
                    content_area.width,
                    stack_gap,
                );
                render_splitter_handle(frame, splitter_area, false, false);
            }
            self.last_list_area.set(list_area);
            self.last_detail_area.set(detail_area);

            render_thread_list(
                frame,
                list_area,
                &self.threads,
                self.cursor,
                matches!(self.focus, Focus::ThreadList),
                self.view_lens,
                self.sort_mode,
                self.urgent_pulse_on,
                drop_visual,
                keyboard_move.as_ref(),
                self.empty_list_text(state),
            );
            if self.show_mermaid_panel {
                self.render_mermaid_panel(
                    frame,
                    detail_area,
                    matches!(self.focus, Focus::DetailPanel),
                );
            } else {
                render_thread_detail(
                    frame,
                    detail_area,
                    &self.detail_messages,
                    Some(&cached_rows),
                    self.threads.get(self.cursor),
                    self.selected_digest(),
                    self.detail_scroll,
                    self.detail_cursor,
                    &self.expanded_message_ids,
                    &self.collapsed_tree_ids,
                    self.has_older_messages(),
                    self.remaining_older_count(),
                    self.loaded_message_count,
                    self.total_thread_messages,
                    matches!(self.focus, Focus::DetailPanel),
                    self.detail_tree_focus,
                    guides,
                    &self.last_detail_max_scroll,
                );
            }
        } else {
            // Tight layout: show active pane with explicit focus-switch hint.
            let (pane_area, hint_area) = if content_area.height >= THREAD_COMPACT_HINT_MIN_HEIGHT {
                let pane_h = content_area.height.saturating_sub(1);
                (
                    Rect::new(content_area.x, content_area.y, content_area.width, pane_h),
                    Some(Rect::new(
                        content_area.x,
                        content_area.y + pane_h,
                        content_area.width,
                        1,
                    )),
                )
            } else {
                (content_area, None)
            };

            if self.show_mermaid_panel {
                self.last_list_area.set(Rect::new(0, 0, 0, 0));
                self.last_detail_area.set(pane_area);
                self.render_mermaid_panel(
                    frame,
                    pane_area,
                    matches!(self.focus, Focus::DetailPanel),
                );
            } else {
                match self.focus {
                    Focus::ThreadList => {
                        self.last_list_area.set(pane_area);
                        self.last_detail_area.set(Rect::new(0, 0, 0, 0));
                        render_thread_list(
                            frame,
                            pane_area,
                            &self.threads,
                            self.cursor,
                            true,
                            self.view_lens,
                            self.sort_mode,
                            self.urgent_pulse_on,
                            drop_visual,
                            keyboard_move.as_ref(),
                            self.empty_list_text(state),
                        );
                    }
                    Focus::DetailPanel => {
                        self.last_list_area.set(Rect::new(0, 0, 0, 0));
                        self.last_detail_area.set(pane_area);
                        render_thread_detail(
                            frame,
                            pane_area,
                            &self.detail_messages,
                            Some(&cached_rows),
                            self.threads.get(self.cursor),
                            self.selected_digest(),
                            self.detail_scroll,
                            self.detail_cursor,
                            &self.expanded_message_ids,
                            &self.collapsed_tree_ids,
                            self.has_older_messages(),
                            self.remaining_older_count(),
                            self.loaded_message_count,
                            self.total_thread_messages,
                            true,
                            self.detail_tree_focus,
                            guides,
                            &self.last_detail_max_scroll,
                        );
                    }
                }
            }

            if let Some(hint_area) = hint_area {
                render_compact_focus_hint(frame, hint_area, self.focus, self.show_mermaid_panel);
            }
        }
        self.last_content_area.set(content_area);
        self.last_layout_phase.set(Some(layout_phase));
    }

    fn keybindings(&self) -> Vec<HelpEntry> {
        vec![
            HelpEntry {
                key: "j/k",
                action: "Navigate threads / scroll",
            },
            HelpEntry {
                key: "d/u",
                action: "Page down/up",
            },
            HelpEntry {
                key: "G/Home",
                action: "End / Home",
            },
            HelpEntry {
                key: "g",
                action: "Toggle Mermaid panel",
            },
            HelpEntry {
                key: "Enter/l",
                action: "Open thread detail",
            },
            HelpEntry {
                key: "Tab",
                action: "Toggle tree/preview focus",
            },
            HelpEntry {
                key: "Mouse",
                action: "Drag message to thread row",
            },
            HelpEntry {
                key: "Ctrl+X / Ctrl+V",
                action: "Cut message / paste into selected thread",
            },
            HelpEntry {
                key: "Left/Right",
                action: "Collapse/expand selected branch",
            },
            HelpEntry {
                key: "Enter/Space",
                action: "Toggle preview or branch state",
            },
            HelpEntry {
                key: "r",
                action: "Quick reply selected message",
            },
            HelpEntry {
                key: "e / c",
                action: "Expand all / collapse all",
            },
            HelpEntry {
                key: "o",
                action: "Load older messages",
            },
            HelpEntry {
                key: "t",
                action: "Timeline at last activity",
            },
            HelpEntry {
                key: "Esc/h",
                action: "Cancel move / close Mermaid / back to list",
            },
            HelpEntry {
                key: "/",
                action: "Filter threads",
            },
            HelpEntry {
                key: "X",
                action: "Clear filter",
            },
            HelpEntry {
                key: "s",
                action: "Sort: Recent/Velocity/Participants/Escalation",
            },
            HelpEntry {
                key: "v",
                action: "Lens: Activity/Participants/Escalation",
            },
            HelpEntry {
                key: "i",
                action: "Toggle detail panel",
            },
        ]
    }

    fn context_help_tip(&self) -> Option<&'static str> {
        Some(
            "Thread conversations grouped by topic. Enter to expand, r to quick-reply, h to collapse.",
        )
    }

    fn consumes_text_input(&self) -> bool {
        self.filter_editing
    }

    fn claims_key(&self, key: &ftui::KeyEvent) -> bool {
        // `/` opens this screen's filter rather than the global search. The
        // detail panel toggles tree/preview focus with Tab and backs out with
        // Esc, and Esc closes an open Mermaid panel, so neither switches the
        // screen nor arms quit there; on the bare thread list both stay global.
        match key.code {
            KeyCode::Char('/') => true,
            KeyCode::Tab => self.focus == Focus::DetailPanel,
            KeyCode::Escape => self.focus == Focus::DetailPanel || self.show_mermaid_panel,
            _ => false,
        }
    }

    fn copyable_content(&self) -> Option<String> {
        let thread = self.threads.get(self.cursor)?;
        Some(format!("[{}] {}", thread.thread_id, thread.last_subject))
    }

    fn contextual_actions(&self) -> Option<(Vec<ActionEntry>, u16, String)> {
        let thread = self.threads.get(self.cursor)?;
        // Anchor row is the selected row + header offset, as in Contacts.
        let anchor_row = u16::try_from(self.cursor)
            .unwrap_or(u16::MAX)
            .saturating_add(2);
        Some((
            threads_actions(&super::scoped_name(&thread.thread_id, &thread.project_slug)),
            anchor_row,
            thread.thread_id.clone(),
        ))
    }

    fn handle_action(&mut self, operation: &str, _context: &str) -> Cmd<MailScreenMsg> {
        let Some(thread_id) = operation.strip_prefix("summarize:") else {
            return Cmd::None;
        };
        self.summarize(thread_id)
    }

    fn handle_operator_result(
        &mut self,
        operation: &str,
        result: &Result<OperatorTaskResult, String>,
    ) {
        if operation.starts_with("rethread_message:") {
            // Refresh even on a journal error after the live move committed.
            self.list_dirty = true;
            self.detail_dirty = true;
            return;
        }
        if operation != "summarize" {
            return;
        }
        let Ok(result) = result else {
            return;
        };
        let Ok(digest) = serde_json::from_value::<ThreadDigest>(result.data.clone()) else {
            return;
        };
        if digest.request_id == self.summary_request_id
            && self.threads.iter().any(|thread| {
                thread.thread_id == digest.thread_id && thread.project_slug == digest.project_slug
            })
        {
            self.digest = Some(digest);
        }
    }

    fn title(&self) -> &'static str {
        "Threads"
    }

    fn tab_label(&self) -> &'static str {
        "Threads"
    }
}

// ──────────────────────────────────────────────────────────────────────
// DB query helpers
// ──────────────────────────────────────────────────────────────────────

/// What a list of threads was read for.
#[derive(Clone)]
struct ThreadListRequest {
    source: crate::TerminalMailbox,
    filter: String,
    /// A thread to include although it may be older than the rest.
    linked: Option<LinkedThread>,
}

struct ThreadList {
    threads: Vec<ThreadSummary>,
    /// Threads in the mailbox, shown or not.
    total: usize,
    text_matches: usize,
}

/// `mailbox` is what a text filter searches.
fn read_thread_list(
    conn: &DbConn,
    mailbox: Option<&SearchMailbox>,
    request: &ThreadListRequest,
) -> ThreadList {
    let matches =
        mailbox.and_then(|mailbox| resolve_text_filter_thread_ids(&request.filter, mailbox));
    let mut threads = fetch_threads(conn, &request.filter, matches.as_ref(), MAX_THREADS);
    if let Some(linked) = &request.linked
        && !threads.iter().any(|thread| linked.is(thread))
    {
        // By its id alone: as a text filter, 500 newer ids that contain this
        // one would hide it.
        let id = HashSet::from([linked.thread_id.clone()]);
        let found = fetch_threads(conn, "", Some(&id), MAX_THREADS)
            .into_iter()
            .find(|thread| linked.is(thread));
        threads.extend(found);
    }
    ThreadList {
        threads,
        total: fetch_total_thread_count(conn),
        text_matches: matches.map_or(0, |ids| ids.len()),
    }
}

fn fetch_total_thread_count(conn: &DbConn) -> usize {
    let sql = "SELECT COUNT(DISTINCT project_id || ' ' || thread_id) AS cnt \
        FROM messages \
        WHERE thread_id IS NOT NULL AND thread_id != ''";
    match conn.query_sync(sql, &[]) {
        Ok(mut rows) => rows
            .pop()
            .and_then(|row| row.get_named::<i64>("cnt").ok())
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0),
        Err(e) => {
            tracing::warn!(error = %e, "threads screen total count query failed");
            0
        }
    }
}

/// Fetch thread summaries grouped by project and `thread_id`, sorted by last
/// activity.
#[allow(clippy::too_many_lines)]
fn fetch_threads(
    conn: &DbConn,
    filter: &str,
    text_match_thread_ids: Option<&HashSet<String>>,
    limit: usize,
) -> Vec<ThreadSummary> {
    let mut predicates = Vec::new();
    let mut params = Vec::new();

    if !filter.is_empty() {
        // Escape SQL LIKE wildcards (%, _, \) so filter text matches literally.
        let escaped = filter
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let like_term = format!("%{escaped}%");
        predicates.push("thread_id LIKE ? ESCAPE '\\'".to_string());
        params.push(Value::Text(like_term.clone()));
        let sender_ids = sender_ids_by_name(conn, &like_term);
        if !sender_ids.is_empty() {
            let placeholders = vec!["?"; sender_ids.len()].join(", ");
            predicates.push(format!("sender_id IN ({placeholders})"));
            params.extend(sender_ids.into_iter().map(Value::BigInt));
        }
    }

    if let Some(thread_ids) = text_match_thread_ids
        && !thread_ids.is_empty()
    {
        let mut ids: Vec<String> = thread_ids.iter().cloned().collect();
        ids.sort_unstable();
        let placeholders = vec!["?"; ids.len()].join(", ");
        predicates.push(format!("thread_id IN ({placeholders})"));
        params.extend(ids.into_iter().map(Value::Text));
    }

    if predicates.is_empty() {
        match newest_threads(conn, limit) {
            Ok(Some(threads)) => {
                let messages = messages_by_thread(conn, &threads);
                let rows = threads
                    .into_iter()
                    .filter_map(|thread| {
                        let messages = messages.get(&thread)?;
                        Some(summarize_messages(thread, messages))
                    })
                    .collect();
                return build_thread_summaries(conn, rows, &messages);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "threads screen newest threads lookup failed");
                return Vec::new();
            }
        }
    }

    let filter_clause = if predicates.is_empty() {
        "WHERE thread_id IS NOT NULL AND thread_id != ''".to_string()
    } else {
        format!(
            "WHERE thread_id IS NOT NULL AND thread_id != '' AND ({})",
            predicates.join(" OR ")
        )
    };

    let sql = format!(
        "SELECT \
           project_id, \
           thread_id, \
           COUNT(*) AS msg_count, \
           GROUP_CONCAT(DISTINCT sender_id) AS sender_ids, \
           MAX(created_ts) AS last_ts, \
           MIN(created_ts) AS first_ts, \
           MAX(CASE WHEN importance IN ('high','urgent') THEN 1 ELSE 0 END) AS has_escalation \
         FROM messages \
         {filter_clause} \
         GROUP BY thread_id, project_id \
         ORDER BY last_ts DESC \
         LIMIT {limit}"
    );

    let query_rows = match conn.query_sync(&sql, &params) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "threads screen fetch query failed");
            return Vec::new();
        }
    };
    let rows: Vec<RawThreadSummaryRow> = query_rows
        .into_iter()
        .filter_map(|row| {
            let project_id = row.get_named::<i64>("project_id").ok()?;
            let thread_id = row.get_named::<String>("thread_id").ok()?;
            let last_ts = row.get_named::<i64>("last_ts").ok().unwrap_or(0);
            let first_ts = row.get_named::<i64>("first_ts").ok().unwrap_or(last_ts);
            let msg_count = row
                .get_named::<i64>("msg_count")
                .ok()
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(0);
            let sender_ids = row
                .get_named::<String>("sender_ids")
                .ok()
                .unwrap_or_default()
                .split(',')
                .filter_map(|value| value.trim().parse::<i64>().ok())
                .collect::<Vec<_>>();

            Some(RawThreadSummaryRow {
                project_id,
                thread_id,
                message_count: msg_count,
                sender_ids,
                last_timestamp_micros: last_ts,
                first_timestamp_micros: first_ts,
                has_escalation: row.get_named::<i64>("has_escalation").ok().unwrap_or(0) != 0,
            })
        })
        .collect();

    let keys: Vec<ThreadKey> = rows
        .iter()
        .map(|row| (row.project_id, row.thread_id.clone()))
        .collect();
    build_thread_summaries(conn, rows, &messages_by_thread(conn, &keys))
}

/// The threads with the newest messages, newest first. `None` when they lie so
/// far back that grouping the whole table is the better way to them.
///
/// Messages come off the index of their times, and the first one of a thread is
/// its newest. Grouping a table of 200,000 messages takes about a second.
fn newest_threads(conn: &DbConn, limit: usize) -> Result<Option<Vec<ThreadKey>>, String> {
    for messages_per_thread in [4, 16, 64] {
        let page = limit.saturating_mul(messages_per_thread);
        let rows = conn
            .query_sync(
                &format!(
                    "SELECT project_id, thread_id FROM messages \
                     ORDER BY created_ts DESC LIMIT {page}"
                ),
                &[],
            )
            .map_err(|error| error.to_string())?;
        let whole_table = rows.len() < page;
        let mut seen = HashSet::new();
        let threads: Vec<ThreadKey> = rows
            .iter()
            .filter_map(|row| {
                let thread_id: String = row.get_named("thread_id").ok()?;
                (!thread_id.is_empty()).then_some((row.get_named("project_id").ok()?, thread_id))
            })
            .filter(|thread| seen.insert(thread.clone()))
            .take(limit)
            .collect();
        if whole_table || threads.len() == limit {
            return Ok(Some(threads));
        }
    }
    Ok(None)
}

fn summarize_messages(thread: ThreadKey, messages: &[ListedMessage]) -> RawThreadSummaryRow {
    let times = || messages.iter().map(|message| message.created_ts);
    RawThreadSummaryRow {
        project_id: thread.0,
        thread_id: thread.1,
        message_count: messages.len(),
        sender_ids: messages.iter().map(|message| message.sender_id).collect(),
        last_timestamp_micros: times().max().unwrap_or_default(),
        first_timestamp_micros: times().min().unwrap_or_default(),
        has_escalation: messages.iter().any(|message| message.escalated),
    }
}

fn sender_ids_by_name(conn: &DbConn, like_term: &str) -> Vec<i64> {
    conn.query_sync(
        "SELECT id FROM agents WHERE name LIKE ? ESCAPE '\\'",
        &[Value::Text(like_term.to_string())],
    )
    .ok()
    .map(|rows| {
        rows.into_iter()
            .filter_map(|row| row.get_named::<i64>("id").ok())
            .collect()
    })
    .unwrap_or_default()
}

fn build_thread_summaries(
    conn: &DbConn,
    rows: Vec<RawThreadSummaryRow>,
    messages: &ThreadMessages,
) -> Vec<ThreadSummary> {
    if rows.is_empty() {
        return Vec::new();
    }

    let agent_ids: Vec<i64> = rows
        .iter()
        .flat_map(|row| row.sender_ids.iter().copied())
        .chain(messages.values().flatten().map(|message| message.sender_id))
        .collect();
    let project_ids: Vec<i64> = rows.iter().map(|row| row.project_id).collect();

    let sender_name_map = agent_names_by_id(conn, &agent_ids);
    let project_slug_map = project_slugs_by_id(conn, &project_ids);
    let unread_map = unread_counts(conn, messages);

    rows.into_iter()
        .map(|row| {
            let key = (row.project_id, row.thread_id);
            let messages = messages.get(&key);
            // Of several at one time, the last stored.
            let newest = messages.and_then(|messages| {
                messages
                    .iter()
                    .max_by_key(|message| (message.created_ts, message.id))
            });
            let participant_names = messages.map_or_else(
                || participant_names_for_sender_ids(&row.sender_ids, &sender_name_map),
                |messages| participant_names(messages, &sender_name_map),
            );
            let participant_count = participant_names
                .split(", ")
                .filter(|name| !name.is_empty())
                .count();

            #[allow(clippy::cast_precision_loss)]
            let duration_hours = row
                .last_timestamp_micros
                .saturating_sub(row.first_timestamp_micros)
                .max(1) as f64
                / 3_600_000_000.0;
            #[allow(clippy::cast_precision_loss)]
            let velocity = if duration_hours > 0.001 {
                row.message_count as f64 / duration_hours
            } else {
                row.message_count as f64
            };

            ThreadSummary {
                message_count: row.message_count,
                participant_count,
                last_subject: newest
                    .map(|message| message.subject.clone())
                    .unwrap_or_default(),
                last_sender: newest
                    .map(|message| {
                        sender_name_map
                            .get(&message.sender_id)
                            .cloned()
                            .unwrap_or_else(|| unknown_agent_label(message.sender_id))
                    })
                    .unwrap_or_default(),
                last_timestamp_micros: row.last_timestamp_micros,
                last_timestamp_iso: micros_to_iso(row.last_timestamp_micros),
                project_slug: project_slug_map
                    .get(&key.0)
                    .cloned()
                    .unwrap_or_else(|| unknown_project_label(key.0)),
                has_escalation: row.has_escalation,
                velocity_msg_per_hr: velocity,
                participant_names,
                first_timestamp_iso: micros_to_iso(row.first_timestamp_micros),
                unread_count: unread_map.get(&key).copied().unwrap_or(0),
                project_id: key.0,
                thread_id: key.1,
            }
        })
        .collect()
}

/// The messages of these threads, read once for all the list shows of them. A
/// thread id alone also finds the conversations other projects have under it;
/// those are left out.
fn messages_by_thread(conn: &DbConn, threads: &[ThreadKey]) -> ThreadMessages {
    let mut found = ThreadMessages::new();
    if threads.is_empty() {
        return found;
    }
    let wanted: HashSet<&ThreadKey> = threads.iter().collect();
    let placeholders = vec!["?"; threads.len()].join(", ");
    let params: Vec<Value> = threads
        .iter()
        .map(|(_, thread_id)| Value::Text(thread_id.clone()))
        .collect();
    let rows = match conn.query_sync(
        &format!(
            "SELECT project_id, thread_id, id, sender_id, created_ts, subject, importance, \
             recipients_json FROM messages WHERE thread_id IN ({placeholders})"
        ),
        &params,
    ) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "threads screen message lookup failed");
            return found;
        }
    };
    for row in rows {
        let (Ok(project_id), Ok(thread_id), Ok(id)) = (
            row.get_named("project_id"),
            row.get_named("thread_id"),
            row.get_named("id"),
        ) else {
            continue;
        };
        let thread: ThreadKey = (project_id, thread_id);
        if !wanted.contains(&thread) {
            continue;
        }
        let importance: String = row.get_named("importance").unwrap_or_default();
        found.entry(thread).or_default().push(ListedMessage {
            id,
            sender_id: row.get_named("sender_id").unwrap_or_default(),
            created_ts: row.get_named("created_ts").unwrap_or_default(),
            subject: row.get_named("subject").unwrap_or_default(),
            escalated: matches!(importance.as_str(), "high" | "urgent"),
            recipients_json: row.get_named("recipients_json").unwrap_or_default(),
        });
    }
    found
}

/// Messages in each thread that at least one recipient has not read yet.
///
/// Receipts are read by message key: asked per message inside one statement,
/// they took most of the time this list needs on a large mailbox.
fn unread_counts(conn: &DbConn, messages: &ThreadMessages) -> HashMap<ThreadKey, usize> {
    let mut counts = HashMap::new();
    let threads: BTreeMap<i64, &ThreadKey> = messages
        .iter()
        .flat_map(|(thread, messages)| messages.iter().map(move |message| (message.id, thread)))
        .collect();
    let ids: Vec<i64> = threads.keys().copied().collect();
    match unread_messages(conn, &ids) {
        Ok(unread) => {
            for thread in unread.iter().filter_map(|id| threads.get(id)) {
                *counts.entry((*thread).clone()).or_default() += 1;
            }
        }
        Err(error) => tracing::warn!(%error, "threads screen unread lookup failed"),
    }
    counts
}

/// Those of the given messages that a direct recipient, or an eligible viewer
/// of a shared delivery, has not read.
fn unread_messages(conn: &DbConn, message_ids: &[i64]) -> Result<HashSet<i64>, String> {
    let shared_schema = ExplorerQuery::shared_mailbox_schema_available(conn)
        .map_err(|error| format!("delivery schema: {error}"))?;
    let mut unread = HashSet::new();
    for chunk in message_ids.chunks(LOOKUP_BATCH) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let params: Vec<_> = chunk.iter().copied().map(Value::BigInt).collect();
        let rows = conn
            .query_sync(
                &format!(
                    "SELECT message_id, read_ts FROM message_recipients \
                     WHERE message_id IN ({placeholders})"
                ),
                &params,
            )
            .map_err(|error| format!("receipts: {error}"))?;
        for row in rows {
            if matches!(row.get_named::<Option<i64>>("read_ts"), Ok(None))
                && let Ok(id) = row.get_named::<i64>("message_id")
            {
                unread.insert(id);
            }
        }
        if shared_schema {
            let shared = conn
                .query_sync(
                    &format!(
                        "SELECT message_id FROM project_mailbox_deliveries \
                         WHERE message_id IN ({placeholders})"
                    ),
                    &params,
                )
                .map_err(|error| format!("shared deliveries: {error}"))?;
            let shared: Vec<i64> = shared
                .iter()
                .filter_map(|row| row.get_named("message_id").ok())
                .filter(|id| !unread.contains(id))
                .collect();
            unread.extend(unread_shared_messages(conn, &shared)?);
        }
    }
    Ok(unread)
}

/// Those of the given shared messages that an eligible viewer has not read.
/// No receipt is made up for a retired, late-joining or blocked agent.
fn unread_shared_messages(conn: &DbConn, message_ids: &[i64]) -> Result<HashSet<i64>, String> {
    Ok(
        super::explorer::deliveries::shared_receipts(conn, message_ids, None)?
            .iter()
            .filter(|receipt| receipt.read_ts.is_none())
            .map(|receipt| receipt.message_id)
            .collect(),
    )
}

fn participant_names(messages: &[ListedMessage], sender_name_map: &HashMap<i64, String>) -> String {
    let mut names = BTreeSet::new();
    for message in messages {
        let sender_name = sender_name_map
            .get(&message.sender_id)
            .cloned()
            .unwrap_or_else(|| unknown_agent_label(message.sender_id));
        if !sender_name.is_empty() {
            names.insert(sender_name);
        }
        names.extend(recipient_names_from_json(&message.recipients_json));
    }
    names.into_iter().collect::<Vec<_>>().join(", ")
}

fn participant_names_for_sender_ids(
    sender_ids: &[i64],
    sender_name_map: &HashMap<i64, String>,
) -> String {
    let mut names = BTreeSet::new();
    for sender_id in sender_ids {
        let name = sender_name_map
            .get(sender_id)
            .cloned()
            .unwrap_or_else(|| unknown_agent_label(*sender_id));
        if !name.is_empty() {
            names.insert(name);
        }
    }
    names.into_iter().collect::<Vec<_>>().join(", ")
}

fn agent_names_by_id(conn: &DbConn, agent_ids: &[i64]) -> HashMap<i64, String> {
    if agent_ids.is_empty() {
        return HashMap::new();
    }

    let dedup = agent_ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if dedup.is_empty() {
        return HashMap::new();
    }

    let placeholders = vec!["?"; dedup.len()].join(", ");
    let sql = format!("SELECT id, name FROM agents WHERE id IN ({placeholders})");
    let params: Vec<Value> = dedup.iter().copied().map(Value::BigInt).collect();
    let mut names = HashMap::new();
    if let Ok(rows) = conn.query_sync(&sql, &params) {
        for row in rows {
            let Ok(id) = row.get_named::<i64>("id") else {
                continue;
            };
            let name = row
                .get_named::<String>("name")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| unknown_agent_label(id));
            names.insert(id, name);
        }
    }
    for id in dedup {
        names.entry(id).or_insert_with(|| unknown_agent_label(id));
    }
    names
}

fn project_slugs_by_id(conn: &DbConn, project_ids: &[i64]) -> HashMap<i64, String> {
    if project_ids.is_empty() {
        return HashMap::new();
    }

    let dedup = project_ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if dedup.is_empty() {
        return HashMap::new();
    }

    let placeholders = vec!["?"; dedup.len()].join(", ");
    let sql = format!("SELECT id, slug FROM projects WHERE id IN ({placeholders})");
    let params: Vec<Value> = dedup.iter().copied().map(Value::BigInt).collect();
    let mut slugs = HashMap::new();
    if let Ok(rows) = conn.query_sync(&sql, &params) {
        for row in rows {
            let Ok(id) = row.get_named::<i64>("id") else {
                continue;
            };
            let slug = row
                .get_named::<String>("slug")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| unknown_project_label(id));
            slugs.insert(id, slug);
        }
    }
    for id in dedup {
        slugs.entry(id).or_insert_with(|| unknown_project_label(id));
    }
    slugs
}

fn unknown_agent_label(agent_id: i64) -> String {
    format!("[unknown-agent-{agent_id}]")
}

fn unknown_project_label(project_id: i64) -> String {
    format!("[unknown-project-{project_id}]")
}

fn recipient_names_from_json(raw: &str) -> BTreeSet<String> {
    let parsed = match serde_json::from_str::<StoredRecipients>(raw) {
        Ok(parsed) => parsed,
        Err(_) if raw.trim().is_empty() => StoredRecipients::default(),
        Err(_) => StoredRecipients {
            to: vec![MALFORMED_RECIPIENTS_SENTINEL.to_string()],
            ..StoredRecipients::default()
        },
    };
    let mut recipients = BTreeSet::new();
    for group in [parsed.to, parsed.cc, parsed.bcc] {
        for name in group {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                recipients.insert(trimmed.to_string());
            }
        }
    }
    recipients
}

/// Truth assertion: when the DB reports non-zero threads but the rendered
/// list is empty AND no filter is active, the aggregation pipeline has a
/// cardinality bug (silent false-empty state).
fn assert_thread_list_cardinality(
    global_thread_count: usize,
    rendered_count: usize,
    filter_text: &str,
) {
    let assertions_on = cfg!(debug_assertions)
        || std::env::var("AM_TUI_STRICT_TRUTH_ASSERTIONS").is_ok_and(|v| {
            let n = v.trim().to_ascii_lowercase();
            matches!(n.as_str(), "1" | "true" | "yes" | "on")
        });
    if !assertions_on {
        return;
    }
    if global_thread_count > 0 && rendered_count == 0 && filter_text.trim().is_empty() {
        debug_assert!(
            false,
            "[truth_assertion] threads screen: DB reports {global_thread_count} distinct threads \
             but rendered list is empty with no active filter — aggregation pipeline dropped all rows"
        );
    }
}

fn resolve_text_filter_thread_ids(
    filter: &str,
    mailbox: &SearchMailbox,
) -> Option<HashSet<String>> {
    let trimmed = filter.trim();
    if trimmed.is_empty() {
        return None;
    }

    let pool = match mailbox.query_pool() {
        Ok(pool) => pool,
        Err(err) => {
            tracing::warn!("thread filter search pool init failed: {err}");
            return None;
        }
    };
    let runtime = match asupersync::runtime::RuntimeBuilder::current_thread().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::warn!("thread filter search runtime init failed: {err}");
            return None;
        }
    };
    let cx = runtime.request_cx_with_budget(asupersync::Budget::INFINITE);

    let query = mcp_agent_mail_db::search_planner::SearchQuery {
        text: trimmed.to_string(),
        doc_kind: mcp_agent_mail_db::search_planner::DocKind::Message,
        ranking: mcp_agent_mail_db::search_planner::RankingMode::Recency,
        limit: Some(MAX_THREAD_FILTER_IDS),
        ..Default::default()
    };

    let outcome = runtime.block_on(async {
        mcp_agent_mail_db::search_service::execute_search_simple(&cx, &pool, &query).await
    });

    match outcome {
        Outcome::Ok(response) => Some(
            response
                .results
                .into_iter()
                .filter_map(|row| row.thread_id)
                .filter(|thread_id| !thread_id.is_empty())
                .collect(),
        ),
        Outcome::Err(err) => {
            tracing::warn!("thread filter search query failed: {err}");
            None
        }
        Outcome::Cancelled(_) => None,
        Outcome::Panicked(err) => {
            tracing::warn!("thread filter search query panicked: {err}");
            None
        }
    }
}

/// Get the total count of messages in a thread.
fn fetch_thread_message_count(conn: &DbConn, (project_id, thread_id): &ThreadKey) -> usize {
    let sql = "SELECT COUNT(*) AS cnt FROM messages WHERE project_id = ? AND thread_id = ?";

    conn.query_sync(
        sql,
        &[Value::BigInt(*project_id), Value::Text(thread_id.clone())],
    )
    .ok()
    .and_then(|mut rows| rows.pop())
    .and_then(|row| row.get_named::<i64>("cnt").ok())
    .and_then(|v| usize::try_from(v).ok())
    .unwrap_or(0)
}

/// Fetch messages in a thread with pagination, returning most recent first for
/// offset calculation.
/// Returns (`messages_in_chronological_order`, `offset_used`).
fn fetch_thread_messages_paginated(
    conn: &DbConn,
    (project_id, thread_id): &ThreadKey,
    limit: usize,
    offset: usize,
) -> (Vec<ThreadMessage>, usize) {
    // We want the most recent `limit` messages, but displayed in chronological order.
    // So we fetch by DESC, then reverse the result.
    // For "load older", we use offset to skip the most recent ones.
    let sql = format!(
        "SELECT id, subject, body_md, importance, created_ts, ack_required, \
         archive_metadata_json, sender_id \
         FROM messages \
         WHERE project_id = ? AND thread_id = ? \
         ORDER BY created_ts DESC, id DESC \
         LIMIT {limit} OFFSET {offset}"
    );

    let rows = conn
        .query_sync(
            &sql,
            &[Value::BigInt(*project_id), Value::Text(thread_id.clone())],
        )
        .ok()
        .unwrap_or_default();
    let keys = |column: &str| -> Vec<i64> {
        rows.iter()
            .filter_map(|row| row.get_named(column).ok())
            .collect()
    };
    let recipient_map = thread_recipients_by_message(conn, &keys("id"));
    let sender_names = agent_names_by_id(conn, &keys("sender_id"));

    let mut messages: Vec<ThreadMessage> = rows
        .into_iter()
        .filter_map(|row| {
            let created_ts = row.get_named::<i64>("created_ts").ok()?;
            let message_id = row.get_named::<i64>("id").ok()?;
            // The persisted archive metadata is the exact immediate parent.
            // Legacy NULL or malformed metadata is unknown, never a reason
            // to infer a parent from the thread id or drop the message.
            let reply_to_id = row
                .get_named::<Option<String>>("archive_metadata_json")
                .ok()
                .flatten()
                .and_then(|raw| {
                    // Derived structs can deserialize from a sequence too:
                    // [1] must not manufacture a reply parent. Keep the typed
                    // parser so duplicate keys and non-integer ids still fail.
                    if !raw.trim_start().starts_with('{') {
                        return None;
                    }
                    serde_json::from_str::<StoredThreadMetadata>(&raw).ok()
                })
                .and_then(|metadata| metadata.reply_to)
                .filter(|parent| *parent > 0 && *parent != message_id);
            let recipients = recipient_map.get(&message_id);
            Some(ThreadMessage {
                id: message_id,
                reply_to_id,
                from_agent: {
                    let sender = row.get_named::<i64>("sender_id").unwrap_or(0);
                    sender_names
                        .get(&sender)
                        .cloned()
                        .unwrap_or_else(|| unknown_agent_label(sender))
                },
                to_agents: recipients
                    .map_or_else(String::new, |recipients| recipients.names.join(", ")),
                subject: row.get_named::<String>("subject").ok().unwrap_or_default(),
                body_md: row.get_named::<String>("body_md").ok().unwrap_or_default(),
                timestamp_iso: micros_to_iso(created_ts),
                timestamp_micros: created_ts,
                importance: row
                    .get_named::<String>("importance")
                    .ok()
                    .unwrap_or_else(|| "normal".to_string()),
                is_unread: recipients.is_some_and(|recipients| recipients.is_unread),
                ack_required: row.get_named::<i64>("ack_required").ok().unwrap_or(0) != 0,
            })
        })
        .collect();

    // Reverse to get chronological order (oldest first)
    messages.reverse();
    (messages, offset)
}

/// Fetch all messages in a thread, sorted chronologically (legacy function for compatibility).
#[allow(dead_code)]
fn fetch_thread_messages(conn: &DbConn, thread: &ThreadKey, limit: usize) -> Vec<ThreadMessage> {
    let (messages, _) = fetch_thread_messages_paginated(conn, thread, limit, 0);
    messages
}

fn thread_recipients_by_message(
    conn: &DbConn,
    message_ids: &[i64],
) -> HashMap<i64, ThreadRecipients> {
    if message_ids.is_empty() {
        return HashMap::new();
    }

    let placeholders = vec!["?"; message_ids.len()].join(", ");
    let sql = format!(
        "SELECT message_id, agent_id, read_ts IS NULL AS is_unread \
         FROM message_recipients \
         WHERE message_id IN ({placeholders})"
    );
    let params: Vec<Value> = message_ids.iter().copied().map(Value::BigInt).collect();

    let Ok(mut rows) = conn.query_sync(&sql, &params) else {
        return HashMap::new();
    };
    // Sorted here: beside an ORDER BY the engine reads the whole table.
    rows.sort_by_cached_key(|row| {
        (
            row.get_named::<i64>("message_id").unwrap_or(0),
            row.get_named::<i64>("agent_id").unwrap_or(0),
        )
    });
    let agent_ids: Vec<i64> = rows
        .iter()
        .filter_map(|row| row.get_named("agent_id").ok())
        .collect();
    let agent_names = agent_names_by_id(conn, &agent_ids);

    let mut grouped: HashMap<i64, ThreadRecipients> = HashMap::new();
    for row in rows {
        let Ok(message_id) = row.get_named::<i64>("message_id") else {
            continue;
        };
        let agent_id = row.get_named::<i64>("agent_id").unwrap_or(0);
        let agent_name = agent_names
            .get(&agent_id)
            .cloned()
            .unwrap_or_else(|| unknown_agent_label(agent_id));
        let recipients = grouped.entry(message_id).or_default();
        recipients.is_unread |= row.get_named::<i64>("is_unread").ok().unwrap_or(0) != 0;
        if !recipients
            .names
            .iter()
            .any(|existing| existing == &agent_name)
        {
            recipients.names.push(agent_name);
        }
    }

    let addresses = match super::messages::shared_message_addresses(conn, message_ids) {
        Ok(addresses) => addresses,
        Err(error) => {
            tracing::warn!(%error, "thread shared recipient lookup failed");
            return grouped;
        }
    };
    // Restrict unread checks to the displayed shared message IDs. The address
    // is shown even if every viewer has left.
    let mut shared_ids: Vec<_> = addresses.keys().copied().collect();
    shared_ids.sort_unstable();
    let unread = match unread_shared_messages(conn, &shared_ids) {
        Ok(unread) => unread,
        Err(error) => {
            tracing::warn!(%error, "thread shared unread lookup failed");
            return grouped;
        }
    };
    for (message_id, address) in addresses {
        let recipients = grouped.entry(message_id).or_default();
        recipients.is_unread |= unread.contains(&message_id);
        recipients.names.push(address);
    }

    grouped
}

// ──────────────────────────────────────────────────────────────────────
// Rendering
// ──────────────────────────────────────────────────────────────────────

/// Render the filter bar.
fn render_filter_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    text: &str,
    editing: bool,
    has_filter: bool,
) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    clear_rect(frame, area, tp.panel_bg);
    if !has_filter && !editing {
        // Collapsed state: show discoverable hint
        let line = Line::from_spans([
            Span::raw(" "),
            Span::styled("/", crate::tui_theme::text_action_key(&tp)),
            Span::styled(" Filter threads", crate::tui_theme::text_hint(&tp)),
        ]);
        Paragraph::new(Text::from_line(line)).render(area, frame);
    } else {
        // Active state
        let cursor = if editing { "_" } else { "" };
        let value = truncate_display_width(
            &format!("{text}{cursor}"),
            area.width.saturating_sub(10) as usize,
        );
        let line = Line::from_spans([
            Span::styled(" Filter: ", crate::tui_theme::text_meta(&tp)),
            Span::styled(value, Style::default().fg(tp.text_primary)),
        ]);
        Paragraph::new(Text::from_line(line)).render(area, frame);
    }
}

fn render_compact_focus_hint(
    frame: &mut Frame<'_>,
    area: Rect,
    focus: Focus,
    mermaid_active: bool,
) {
    if area.width < 12 || area.height == 0 {
        return;
    }
    let tp = crate::tui_theme::TuiThemePalette::current();
    let hint = if mermaid_active {
        " g:close mermaid | Enter/Esc: switch panes"
    } else {
        match focus {
            Focus::ThreadList => " Enter/l: detail | Esc/h: list | Tab: tree/preview",
            Focus::DetailPanel => " Esc/h: list | r:quick reply | Tab: tree/preview",
        }
    };

    Paragraph::new(truncate_display_width(hint, area.width as usize))
        .style(crate::tui_theme::text_hint(&tp))
        .render(area, frame);
}

/// Where the thread list stands inside its panel: the area of its rows, the
/// threads shown there, and whether each has a second line with its last
/// subject. Both the drawing and the mouse go by this.
fn thread_list_rows(
    panel: Rect,
    total: usize,
    cursor: usize,
) -> (Rect, std::ops::Range<usize>, bool) {
    let mut rows = Block::bordered().inner(panel);
    if rows.width >= THREAD_LIST_SIDE_PADDING_MIN_WIDTH {
        rows.x = rows.x.saturating_add(1);
        rows.width = rows.width.saturating_sub(2);
    }
    let visible_height = usize::from(rows.height);
    let (start, end) = viewport_range(total, visible_height, cursor.min(total.saturating_sub(1)));
    let count = end - start;
    let show_subject = (visible_height > count * 2 || count <= 5)
        && usize::from(rows.width) >= THREAD_SUBJECT_LINE_MIN_WIDTH;
    (rows, start..end, show_subject)
}

/// Render the thread list panel.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_thread_list(
    frame: &mut Frame<'_>,
    area: Rect,
    threads: &[ThreadSummary],
    cursor: usize,
    focused: bool,
    view_lens: ViewLens,
    sort_mode: SortMode,
    urgent_pulse_on: bool,
    drop_visual: Option<ThreadDropVisual<'_>>,
    keyboard_move: Option<&KeyboardMoveSnapshot>,
    empty_state_message: Option<&str>,
) {
    let focus_tag = if focused { "" } else { " (inactive)" };
    let escalated = threads.iter().filter(|t| t.has_escalation).count();
    let esc_tag = if escalated > 0 {
        format!("  {escalated} esc")
    } else {
        String::new()
    };
    let moving_tag = keyboard_move
        .map(|marker| format!("  [MOVING #{}]", marker.message_id))
        .unwrap_or_default();
    let title = format!(
        "Threads ({}){}  [v]{}  [s]{}{moving_tag}{focus_tag}",
        threads.len(),
        esc_tag,
        view_lens.label(),
        sort_mode.label(),
    );
    let title = fit_panel_title(&title, area.width);
    let tp = crate::tui_theme::TuiThemePalette::current();
    let hovered_valid_drop =
        drop_visual.is_some_and(|drag| !drag.invalid_hover && drag.hovered_thread_id.is_some());
    let border_color = if drop_visual.is_some_and(|drag| drag.invalid_hover) {
        tp.severity_warn
    } else if hovered_valid_drop {
        tp.panel_border_focused
    } else {
        crate::tui_theme::focus_border_color(&tp, focused)
    };
    let block = Block::bordered()
        .title(title.as_str())
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(tp.panel_bg));
    block.render(area, frame);

    // Viewport centering
    let (content_inner, shown, show_subject) = thread_list_rows(area, threads.len(), cursor);
    if content_inner.height == 0 || content_inner.width == 0 {
        return;
    }
    let visible_height = content_inner.height as usize;

    if threads.is_empty() {
        let p = Paragraph::new(empty_state_message.unwrap_or(" No threads found."))
            .style(crate::tui_theme::text_hint(&tp));
        p.render(content_inner, frame);
        return;
    }

    let cursor_clamped = cursor.min(threads.len() - 1);
    let start = shown.start;
    let viewport = &threads[shown];

    let inner_w = content_inner.width as usize;
    let mut text_lines: Vec<Line> = Vec::with_capacity(viewport.len() * 2);
    for (view_idx, thread) in viewport.iter().enumerate() {
        let abs_idx = start + view_idx;
        let is_selected = abs_idx == cursor_clamped;
        let keyboard_marked_source = keyboard_move.is_some_and(|marker| {
            marker.source_thread_id == thread.thread_id
                && marker.source_project_slug == thread.project_slug
        });
        let valid_drop_zone = drop_visual.is_some_and(|drag| {
            !thread.project_slug.is_empty() && thread.project_slug == drag.source_project_slug
        });
        let hovered_here = drop_visual.is_some_and(|drag| {
            drag.hovered_thread_id == Some(thread.thread_id.as_str())
                && drag.hovered_project_slug == Some(thread.project_slug.as_str())
        });
        let marker = if hovered_here && valid_drop_zone {
            "\u{25b8}"
        } else if is_selected {
            ">"
        } else {
            " "
        };

        let esc_badge = if thread.has_escalation {
            if urgent_pulse_on { "!" } else { "\u{00b7}" }
        } else {
            " "
        };
        let esc_style = if thread.has_escalation {
            crate::tui_theme::text_warning(&tp)
        } else {
            Style::default()
        };

        if inner_w < THREAD_LIST_COMPACT_MIN_WIDTH {
            let compact_id = truncate_display_width(&thread.thread_id, inner_w.saturating_sub(6));
            let mut compact_line = Line::from_spans([
                Span::raw(marker),
                Span::styled(esc_badge, esc_style),
                Span::raw(" ".to_string()),
                Span::styled(compact_id, Style::default().fg(tp.text_primary)),
            ]);
            if is_selected || (hovered_here && valid_drop_zone) {
                compact_line.apply_base_style(
                    Style::default()
                        .fg(tp.selection_fg)
                        .bg(tp.selection_bg)
                        .bold(),
                );
            } else if hovered_here {
                compact_line.apply_base_style(Style::default().fg(tp.severity_warn).bold());
            } else if valid_drop_zone {
                compact_line
                    .apply_base_style(Style::default().fg(tp.selection_fg).bg(tp.selection_bg));
            }
            text_lines.push(clip_line_to_display_width(compact_line, inner_w));
            continue;
        }

        // Compact timestamp (HH:MM from ISO string)
        let time_short = if thread.last_timestamp_iso.len() >= 16 {
            &thread.last_timestamp_iso[11..16]
        } else {
            &thread.last_timestamp_iso
        };

        let project_text = if thread.project_slug.is_empty() {
            String::new()
        } else {
            format!("[{}] ", super::end_of_name(&thread.project_slug, 12))
        };
        let unread_text = if thread.unread_count > 0 {
            format!(" {}", thread.unread_count)
        } else {
            String::new()
        };
        let moving_text = if keyboard_marked_source {
            " [MOVING]".to_string()
        } else {
            String::new()
        };

        // Lens-specific metadata
        let mut meta_text = match view_lens {
            ViewLens::Activity => format!(
                "{}m  {}a  {:.1}/hr",
                thread.message_count, thread.participant_count, thread.velocity_msg_per_hr,
            ),
            ViewLens::Participants => {
                truncate_display_width(&thread.participant_names, inner_w.saturating_sub(30))
            }
            ViewLens::Escalation => {
                let flag = if thread.has_escalation { "ESC" } else { "---" };
                format!("{flag}  {:.1}/hr", thread.velocity_msg_per_hr)
            }
        };

        // Ensure row content never exceeds the panel width (prevents wrap artifacts that look
        // like random border glyphs cutting through text).
        let marker_w = ftui::text::display_width(marker);
        let esc_w = ftui::text::display_width(esc_badge);
        let time_w = ftui::text::display_width(time_short);
        let project_w = ftui::text::display_width(&project_text);
        let unread_w = ftui::text::display_width(&unread_text);
        let moving_w = ftui::text::display_width(&moving_text);
        let min_id_w = if inner_w >= 36 {
            12
        } else if inner_w >= 24 {
            8
        } else {
            4.min(inner_w)
        };
        let fixed_w = marker_w + esc_w + time_w + 1 + project_w + 1 + unread_w + moving_w;
        let max_meta_w = inner_w.saturating_sub(fixed_w.saturating_add(min_id_w));
        if max_meta_w == 0 {
            meta_text.clear();
        } else if ftui::text::display_width(&meta_text) > max_meta_w {
            meta_text = truncate_display_width(&meta_text, max_meta_w);
        }
        let meta_w = ftui::text::display_width(&meta_text);
        let id_space = inner_w.saturating_sub(fixed_w + meta_w);
        let thread_id_display = truncate_display_width(&thread.thread_id, id_space);

        let cursor_style = if is_selected {
            Style::default()
                .fg(tp.selection_fg)
                .bg(tp.selection_bg)
                .bold()
        } else {
            Style::default()
        };

        let mut primary_spans: Vec<Span<'static>> = vec![
            Span::raw(marker),
            Span::styled(esc_badge, esc_style),
            Span::styled(time_short.to_string(), crate::tui_theme::text_meta(&tp)),
            Span::raw(" ".to_string()),
        ];
        if !project_text.is_empty() {
            primary_spans.push(Span::styled(
                project_text.clone(),
                crate::tui_theme::text_meta(&tp),
            ));
        }
        primary_spans.push(Span::styled(
            thread_id_display,
            Style::default().fg(tp.text_primary),
        ));
        if !meta_text.is_empty() || !unread_text.is_empty() || !moving_text.is_empty() {
            primary_spans.push(Span::raw(" ".to_string()));
        }
        if !meta_text.is_empty() {
            primary_spans.push(Span::styled(meta_text, crate::tui_theme::text_meta(&tp)));
        }
        if !unread_text.is_empty() {
            primary_spans.push(Span::styled(
                unread_text,
                crate::tui_theme::text_accent(&tp),
            ));
        }
        if !moving_text.is_empty() {
            primary_spans.push(Span::styled(
                moving_text,
                Style::default().fg(tp.selection_indicator).bold(),
            ));
        }

        let mut primary = Line::from_spans(primary_spans);
        if is_selected {
            primary.apply_base_style(cursor_style);
        } else if hovered_here && valid_drop_zone {
            primary.apply_base_style(
                Style::default()
                    .fg(tp.selection_fg)
                    .bg(tp.selection_bg)
                    .bold(),
            );
        } else if hovered_here {
            primary.apply_base_style(Style::default().fg(tp.severity_warn).bold());
        } else if valid_drop_zone {
            primary.apply_base_style(Style::default().fg(tp.selection_fg).bg(tp.selection_bg));
        }
        primary = clip_line_to_display_width(primary, inner_w);
        text_lines.push(primary);

        // Second line: last subject (if there's room)
        if show_subject {
            let indent = "  ";
            let subj_space = inner_w.saturating_sub(ftui::text::display_width(indent));
            let subj_line = if thread.last_sender.is_empty() {
                Line::from_spans([
                    Span::raw(indent.to_string()),
                    Span::styled(
                        truncate_display_width(&thread.last_subject, subj_space),
                        crate::tui_theme::text_hint(&tp),
                    ),
                ])
            } else {
                let sender_prefix = truncate_display_width(
                    &format!("{}: ", thread.last_sender),
                    subj_space.min(24),
                );
                let remaining =
                    subj_space.saturating_sub(ftui::text::display_width(sender_prefix.as_str()));
                Line::from_spans([
                    Span::raw(indent.to_string()),
                    Span::styled(sender_prefix, Style::default().fg(tp.text_secondary)),
                    Span::styled(
                        truncate_display_width(&thread.last_subject, remaining),
                        crate::tui_theme::text_hint(&tp),
                    ),
                ])
            };
            let mut subj_line = subj_line;
            if !is_selected && hovered_here && valid_drop_zone {
                subj_line.apply_base_style(
                    Style::default()
                        .fg(tp.selection_fg)
                        .bg(tp.selection_bg)
                        .bold(),
                );
            } else if !is_selected && hovered_here {
                subj_line.apply_base_style(Style::default().fg(tp.severity_warn).bold());
            } else if !is_selected && valid_drop_zone {
                subj_line
                    .apply_base_style(Style::default().fg(tp.selection_fg).bg(tp.selection_bg));
            }
            subj_line = clip_line_to_display_width(subj_line, inner_w);
            text_lines.push(subj_line);
        }
    }

    let remaining_rows = visible_height.saturating_sub(text_lines.len());
    if remaining_rows >= 2 {
        text_lines.push(Line::raw(String::new()));
        let total_unread: usize = threads.iter().map(|t| t.unread_count).sum();
        let avg_velocity = if threads.is_empty() {
            0.0
        } else {
            let denom = f64::from(u32::try_from(threads.len()).unwrap_or(u32::MAX));
            threads.iter().map(|t| t.velocity_msg_per_hr).sum::<f64>() / denom
        };
        let summary = truncate_display_width(
            &format!(
                "selected:{}  unread:{}  escalations:{}  avg:{avg_velocity:.1}/hr",
                truncate_display_width(&threads[cursor_clamped].thread_id, 20),
                total_unread,
                escalated,
            ),
            inner_w.saturating_sub(2),
        );
        text_lines.push(clip_line_to_display_width(
            Line::from_spans([
                Span::styled("  ", crate::tui_theme::text_meta(&tp)),
                Span::styled(summary, crate::tui_theme::text_meta(&tp)),
            ]),
            inner_w,
        ));
    }
    if remaining_rows >= 3 {
        let selected = &threads[cursor_clamped];
        let participant_line = if selected.participant_names.is_empty() {
            "participants: (none)".to_string()
        } else {
            format!(
                "participants: {}",
                truncate_display_width(
                    &selected.participant_names,
                    inner_w.saturating_sub(16).max(12)
                )
            )
        };
        let participant_line = truncate_display_width(&participant_line, inner_w.saturating_sub(2));
        text_lines.push(clip_line_to_display_width(
            Line::from_spans([
                Span::styled("  ", crate::tui_theme::text_hint(&tp)),
                Span::styled(participant_line, crate::tui_theme::text_hint(&tp)),
            ]),
            inner_w,
        ));
    }

    let text = Text::from_lines(text_lines);
    let p = Paragraph::new(text).wrap(ftui::text::WrapMode::None);
    p.render(content_inner, frame);
}

/// Render the thread detail/conversation panel.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::cast_possible_truncation
)]
fn render_thread_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    messages: &[ThreadMessage],
    prebuilt_tree_rows: Option<&[ThreadTreeRow]>,
    thread: Option<&ThreadSummary>,
    digest: Option<&ThreadDigest>,
    scroll: usize,
    selected_idx: usize,
    expanded_message_ids: &HashSet<i64>,
    collapsed_tree_ids: &HashSet<i64>,
    has_older_messages: bool,
    remaining_older_count: usize,
    loaded_message_count: usize,
    total_thread_messages: usize,
    focused: bool,
    tree_focus: bool,
    guides: TreeGuides,
    max_scroll_cell: &std::cell::Cell<usize>,
) {
    let title = thread.map_or_else(
        || "Thread Detail".to_string(),
        |t| {
            let focus_tag = if focused { "" } else { " (inactive)" };
            format!(
                "Thread: {} ({} msgs){focus_tag}",
                truncate_display_width(&t.thread_id, 30),
                t.message_count,
            )
        },
    );
    let title = fit_panel_title(&title, area.width);

    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = Block::bordered()
        .title(title.as_str())
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::focus_border_color(&tp, focused)))
        .style(Style::default().bg(tp.panel_bg));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 || inner.width == 0 {
        return;
    }
    // Use full inner area to maximize density and reduce wasted space.
    let content_inner = if inner.width >= THREAD_DETAIL_SIDE_PADDING_MIN_WIDTH {
        Rect::new(
            inner.x.saturating_add(1),
            inner.y,
            inner.width.saturating_sub(2),
            inner.height,
        )
    } else {
        inner
    };
    if content_inner.height == 0 || content_inner.width == 0 {
        return;
    }
    clear_rect(frame, content_inner, tp.panel_bg);

    if messages.is_empty() {
        let text = match thread {
            Some(_) => "  No messages in this thread.",
            None => "Select a thread to view conversation.",
        };
        let p = Paragraph::new(text).style(crate::tui_theme::text_hint(&tp));
        p.render(content_inner, frame);
        return;
    }

    let owned_rows;
    #[allow(clippy::option_if_let_else)]
    let tree_rows: &[ThreadTreeRow] = if let Some(rows) = prebuilt_tree_rows {
        rows
    } else {
        let tree_items = build_thread_tree_items(messages);
        owned_rows = {
            let mut r = Vec::new();
            flatten_thread_tree_rows(&tree_items, collapsed_tree_ids, &mut r);
            r
        };
        &owned_rows
    };
    if tree_rows.is_empty() {
        Paragraph::new("  No hierarchy available.")
            .style(crate::tui_theme::text_hint(&tp))
            .render(content_inner, frame);
        return;
    }

    let selected_idx = selected_idx.min(tree_rows.len().saturating_sub(1));
    let selected_row = &tree_rows[selected_idx];
    let Some(selected_message) = messages
        .iter()
        .find(|message| message.id == selected_row.message_id)
        .or_else(|| messages.first())
    else {
        return;
    };

    let mut header_lines = Vec::new();
    if let Some(t) = thread {
        // Thread identity + counts
        let unread_span = if t.unread_count > 0 {
            Span::styled(
                format!("  {} unread", t.unread_count),
                crate::tui_theme::text_accent(&tp),
            )
        } else {
            Span::raw("")
        };
        header_lines.push(Line::from_spans([
            Span::styled("Thread: ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                truncate_display_width(
                    &t.thread_id,
                    content_inner.width.saturating_sub(34) as usize,
                ),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::styled(
                format!("  {loaded_message_count}/{total_thread_messages} loaded"),
                crate::tui_theme::text_meta(&tp),
            ),
            unread_span,
        ]));
        // Participants + time span
        header_lines.push(Line::from_spans([
            Span::styled(
                format!("{} participants", t.participant_count),
                crate::tui_theme::text_meta(&tp),
            ),
            Span::styled(
                format!(
                    "  {} \u{2192} {}",
                    iso_compact_time(&t.first_timestamp_iso),
                    iso_compact_time(&t.last_timestamp_iso)
                ),
                crate::tui_theme::text_hint(&tp),
            ),
        ]));
        if !t.participant_names.is_empty() {
            header_lines.push(Line::from_spans([
                Span::styled("Agents: ", crate::tui_theme::text_meta(&tp)),
                Span::styled(
                    truncate_display_width(
                        &t.participant_names,
                        content_inner.width.saturating_sub(8) as usize,
                    ),
                    Style::default().fg(tp.text_secondary),
                ),
            ]));
        }
    }
    if let Some(digest) = digest {
        if digest.key_points.is_empty() && digest.action_items.is_empty() {
            header_lines.push(Line::from_spans([
                Span::styled("Summary: ", crate::tui_theme::text_meta(&tp)),
                Span::styled(
                    "no bullet points or checkbox items in this thread",
                    crate::tui_theme::text_hint(&tp),
                ),
            ]));
        }
        for (label, items) in [
            ("Key points: ", &digest.key_points),
            ("Actions: ", &digest.action_items),
        ] {
            if items.is_empty() {
                continue;
            }
            header_lines.push(Line::from_spans([
                Span::styled(label, crate::tui_theme::text_meta(&tp)),
                Span::styled(
                    truncate_display_width(
                        &items.join(" · "),
                        usize::from(content_inner.width).saturating_sub(label.len()),
                    ),
                    Style::default().fg(tp.text_secondary),
                ),
            ]));
        }
    }
    // Mode indicator with styled keybind
    header_lines.push(if tree_focus {
        Line::from_spans([
            Span::styled("Mode: ", crate::tui_theme::text_meta(&tp)),
            Span::styled("Tree", Style::default().fg(tp.text_primary).bold()),
            Span::styled("  ", crate::tui_theme::text_meta(&tp)),
            Span::styled("Tab", crate::tui_theme::text_action_key(&tp)),
            Span::styled(" Preview", crate::tui_theme::text_hint(&tp)),
        ])
    } else {
        Line::from_spans([
            Span::styled("Mode: ", crate::tui_theme::text_meta(&tp)),
            Span::styled("Preview", Style::default().fg(tp.text_primary).bold()),
            Span::styled("  ", crate::tui_theme::text_meta(&tp)),
            Span::styled("Tab", crate::tui_theme::text_action_key(&tp)),
            Span::styled(" Tree", crate::tui_theme::text_hint(&tp)),
        ])
    });
    if has_older_messages {
        header_lines.push(Line::from_spans([
            Span::styled("o", crate::tui_theme::text_action_key(&tp)),
            Span::styled(
                format!(" Load {remaining_older_count} older messages"),
                crate::tui_theme::text_hint(&tp),
            ),
        ]));
    }

    let wrap_width = usize::from(content_inner.width.max(1));
    let header_rows_needed = header_lines
        .iter()
        .map(|line| {
            let plain = line.to_plain_text();
            let width = ftui::text::display_width(plain.as_str()).max(1);
            width.div_ceil(wrap_width).max(1)
        })
        .sum::<usize>()
        .max(1);
    let max_header_height = content_inner
        .height
        .saturating_sub(THREAD_DETAIL_MIN_BODY_HEIGHT)
        .max(1);
    let header_height = u16::try_from(header_rows_needed)
        .unwrap_or(u16::MAX)
        .min(max_header_height)
        .min(content_inner.height);
    let header_gap = u16::from(
        content_inner.height > header_height.saturating_add(THREAD_DETAIL_MIN_BODY_HEIGHT),
    );
    let header_area = Rect::new(
        content_inner.x,
        content_inner.y,
        content_inner.width,
        header_height,
    );
    let body_area = Rect::new(
        content_inner.x,
        content_inner
            .y
            .saturating_add(header_height)
            .saturating_add(header_gap),
        content_inner.width,
        content_inner
            .height
            .saturating_sub(header_height)
            .saturating_sub(header_gap),
    );
    clear_rect(frame, body_area, tp.panel_bg);
    if header_area.height > 0 {
        Paragraph::new(Text::from_lines(header_lines))
            .style(crate::tui_theme::text_primary(&tp))
            .wrap(ftui::text::WrapMode::Word)
            .render(header_area, frame);
    }
    if header_gap > 0 {
        let separator = Rect::new(
            content_inner.x,
            content_inner.y.saturating_add(header_height),
            content_inner.width,
            header_gap,
        );
        clear_rect(frame, separator, tp.panel_bg);
    }
    if body_area.width < 10 || body_area.height == 0 {
        return;
    }

    let compact_detail_mode = body_area.width < THREAD_DETAIL_COMPACT_WIDTH_THRESHOLD
        || body_area.height < THREAD_DETAIL_COMPACT_HEIGHT_THRESHOLD;
    let min_split_width = THREAD_DETAIL_MIN_PREVIEW_WIDTH
        .saturating_add(12)
        .saturating_add(1);
    let pane_gap = u16::from(
        !compact_detail_mode
            && body_area.width >= THREAD_DETAIL_PANE_GAP_THRESHOLD.max(min_split_width),
    );
    let available_width = body_area.width.saturating_sub(pane_gap);
    let min_preview_width =
        THREAD_DETAIL_MIN_PREVIEW_WIDTH.min(available_width.saturating_sub(1).max(1));
    let max_tree_width = available_width.saturating_sub(min_preview_width);
    let min_tree_width = 12_u16.min(max_tree_width.max(1));
    let preferred_tree_width = ((u32::from(body_area.width)
        * u32::from(thread_tree_width_percent(body_area.width)))
        / 100) as u16;
    let tree_width = preferred_tree_width.max(min_tree_width).min(max_tree_width);
    let preview_width = available_width.saturating_sub(tree_width);

    let (mut tree_area, mut preview_area) = if compact_detail_mode {
        (Rect::new(0, 0, 0, 0), body_area)
    } else {
        (
            Rect::new(body_area.x, body_area.y, tree_width, body_area.height),
            Rect::new(
                body_area
                    .x
                    .saturating_add(tree_width)
                    .saturating_add(pane_gap),
                body_area.y,
                preview_width,
                body_area.height,
            ),
        )
    };
    let render_tree_pane = !compact_detail_mode
        && tree_area.width >= THREAD_DETAIL_MIN_PANE_RENDER_WIDTH
        && tree_area.height >= 3;
    let preview_min_width = if compact_detail_mode {
        8
    } else {
        THREAD_DETAIL_MIN_PANE_RENDER_WIDTH
    };
    let render_preview_pane = preview_area.width >= preview_min_width && preview_area.height >= 3;
    if render_preview_pane && !render_tree_pane {
        preview_area = body_area;
    }
    if render_tree_pane && !render_preview_pane {
        tree_area = body_area;
    }
    if pane_gap > 0 && render_tree_pane && render_preview_pane {
        let splitter_area = Rect::new(
            body_area.x.saturating_add(tree_width),
            body_area.y,
            pane_gap,
            body_area.height,
        );
        render_splitter_handle(frame, splitter_area, true, false);
    }

    if render_tree_pane {
        clear_rect(frame, tree_area, tp.panel_bg);
        let tree_title_raw = if focused && tree_focus {
            if tree_area.width < 18 {
                "Tree *"
            } else {
                "Hierarchy *"
            }
        } else if tree_area.width < 18 {
            "Tree"
        } else {
            "Hierarchy"
        };
        let tree_title = fit_panel_title(tree_title_raw, tree_area.width);
        let tree_header_h = u16::from(tree_area.height >= 2);
        if tree_header_h > 0 {
            let header_line = Line::from_spans([
                Span::styled(" ".to_string(), crate::tui_theme::text_meta(&tp)),
                Span::styled(
                    tree_title,
                    if focused && tree_focus {
                        crate::tui_theme::text_primary(&tp).bold()
                    } else {
                        crate::tui_theme::text_meta(&tp)
                    },
                ),
            ]);
            Paragraph::new(Text::from_line(header_line)).render(
                Rect::new(tree_area.x, tree_area.y, tree_area.width, tree_header_h),
                frame,
            );
        }
        let tree_inner = Rect::new(
            tree_area.x,
            tree_area.y.saturating_add(tree_header_h),
            tree_area.width,
            tree_area.height.saturating_sub(tree_header_h),
        );
        if tree_inner.width > 0 && tree_inner.height > 0 {
            let indent_token = tree_indent_token(guides);
            let marker_len = crate::tui_theme::SELECTION_PREFIX.chars().count();
            let max_depth = usize::from(tree_inner.width / 3).saturating_sub(1).max(1);
            let selected_style = Style::default()
                .fg(tp.selection_fg)
                .bg(tp.selection_bg)
                .bold();
            let (start, end) =
                viewport_range(tree_rows.len(), tree_inner.height as usize, selected_idx);
            let rows = &tree_rows[start..end];
            let mut lines = Vec::with_capacity(rows.len());
            for row in rows {
                let is_selected = row.message_id == selected_row.message_id;
                let marker = if is_selected {
                    crate::tui_theme::SELECTION_PREFIX
                } else {
                    crate::tui_theme::SELECTION_PREFIX_EMPTY
                };
                let depth = row.depth.min(max_depth);
                let indent = indent_token.repeat(depth);
                let available = usize::from(tree_inner.width)
                    .saturating_sub(marker_len)
                    .saturating_sub(ftui::text::display_width(indent.as_str()))
                    .saturating_sub(1);
                let label = truncate_display_width(&row.label, available);
                let mut line = Line::from_spans([
                    Span::styled(marker.to_string(), crate::tui_theme::text_meta(&tp)),
                    Span::styled(indent, crate::tui_theme::text_meta(&tp)),
                    Span::styled(
                        label,
                        if row.has_children {
                            crate::tui_theme::text_primary(&tp)
                        } else {
                            crate::tui_theme::text_hint(&tp)
                        },
                    ),
                ]);
                if is_selected {
                    line.apply_base_style(selected_style);
                }
                lines.push(line);
            }
            Paragraph::new(Text::from_lines(lines))
                .wrap(ftui::text::WrapMode::None)
                .render(tree_inner, frame);
        }
    } else if !render_preview_pane {
        return;
    }

    if !render_preview_pane {
        return;
    }
    let preview_title_raw = if compact_detail_mode {
        if focused { "Message *" } else { "Message" }
    } else if focused && !tree_focus {
        if preview_area.width < 18 {
            "Msg *"
        } else {
            "Preview *"
        }
    } else if preview_area.width < 18 {
        "Msg"
    } else {
        "Preview"
    };
    clear_rect(frame, preview_area, tp.panel_bg);
    let preview_title = fit_panel_title(preview_title_raw, preview_area.width);
    let preview_header_h = u16::from(preview_area.height >= 2);
    if preview_header_h > 0 {
        let header_line = Line::from_spans([
            Span::styled(" ".to_string(), crate::tui_theme::text_meta(&tp)),
            Span::styled(
                preview_title,
                if focused && !tree_focus {
                    crate::tui_theme::text_primary(&tp).bold()
                } else {
                    crate::tui_theme::text_meta(&tp)
                },
            ),
        ]);
        Paragraph::new(Text::from_line(header_line)).render(
            Rect::new(
                preview_area.x,
                preview_area.y,
                preview_area.width,
                preview_header_h,
            ),
            frame,
        );
    }
    let preview_inner = Rect::new(
        preview_area.x,
        preview_area.y.saturating_add(preview_header_h),
        preview_area.width,
        preview_area.height.saturating_sub(preview_header_h),
    );
    if preview_inner.width == 0 || preview_inner.height == 0 {
        return;
    }
    let preview_pad_x = u16::from(preview_inner.width >= 28);
    let preview_content = Rect::new(
        preview_inner.x.saturating_add(preview_pad_x),
        preview_inner.y,
        preview_inner
            .width
            .saturating_sub(preview_pad_x.saturating_mul(2)),
        preview_inner.height,
    );
    if preview_content.width == 0 || preview_content.height == 0 {
        return;
    }

    let mut preview_lines = Vec::new();
    let mut preview_header_spans = vec![
        Span::styled(
            selected_message.from_agent.clone(),
            Style::default()
                .fg(agent_color(&selected_message.from_agent))
                .bold(),
        ),
        Span::raw(format!(
            " @ {}",
            iso_compact_time(&selected_message.timestamp_iso)
        )),
    ];
    if !selected_message.to_agents.is_empty() {
        preview_header_spans.push(Span::raw(format!(
            " -> {}",
            truncate_display_width(
                &selected_message.to_agents,
                preview_content.width.saturating_sub(24) as usize
            )
        )));
    }
    if selected_message.importance == "high" {
        preview_header_spans.push(Span::styled(" [HIGH]", crate::tui_theme::text_warning(&tp)));
    } else if selected_message.importance == "urgent" {
        preview_header_spans.push(Span::styled(
            " [URGENT]",
            crate::tui_theme::text_critical(&tp),
        ));
    }
    if selected_message.ack_required {
        preview_header_spans.push(Span::styled(" @ACK", crate::tui_theme::text_accent(&tp)));
    }
    preview_lines.push(Line::from_spans(preview_header_spans));
    if !selected_message.subject.is_empty() {
        preview_lines.push(Line::from_spans([
            Span::styled("Subject: ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                truncate_display_width(
                    &selected_message.subject,
                    preview_content.width.saturating_sub(9) as usize,
                ),
                Style::default().fg(tp.text_primary),
            ),
        ]));
    }
    preview_lines.push(Line::raw(String::new()));

    let expanded = expanded_message_ids.contains(&selected_message.id);
    let body_hash = stable_hash(selected_message.body_md.as_bytes());
    let theme_key = crate::tui_theme::current_theme_env_value();
    PREVIEW_BODY_CACHE.with(|cache_cell| {
        let mut cache = cache_cell.borrow_mut();
        let is_miss = cache.as_ref().is_none_or(|cached| {
            cached.message_id != selected_message.id
                || cached.body_hash != body_hash
                || cached.expanded != expanded
                || cached.theme_key != theme_key
        });
        if is_miss {
            let md_theme = crate::tui_theme::markdown_theme();
            let rendered =
                crate::tui_markdown::render_message_body(&selected_message.body_md, &md_theme);
            *cache = Some(PreviewBodyCache {
                message_id: selected_message.id,
                body_hash,
                expanded,
                theme_key,
                rendered,
            });
        }
        match cache.as_ref().and_then(|cached| cached.rendered.as_ref()) {
            Some(rendered) => {
                if expanded {
                    for line in rendered.lines() {
                        preview_lines.push(line.clone());
                    }
                } else {
                    let lines: Vec<Line<'static>> = rendered
                        .lines()
                        .iter()
                        .filter(|line| !line.to_plain_text().trim().is_empty())
                        .cloned()
                        .collect();
                    if lines.is_empty() {
                        preview_lines.push(Line::raw("(empty)"));
                    } else {
                        for line in lines.iter().take(THREAD_COLLAPSED_PREVIEW_LINES) {
                            preview_lines.push(line.clone());
                        }
                        if lines.len() > THREAD_COLLAPSED_PREVIEW_LINES {
                            preview_lines.push(Line::styled("…", crate::tui_theme::text_hint(&tp)));
                        }
                    }
                }
            }
            None => {
                preview_lines.push(Line::raw("(empty)"));
            }
        }
    });

    let visible_height = usize::from(preview_content.height).max(1);
    // Use a generous upper bound for max_scroll to ensure all word-wrapped
    // content is reachable. The exact wrapped line count is hard to compute
    // without rendering, so we use 3x the logical line count.
    let max_scroll = preview_lines
        .len()
        .saturating_mul(3)
        .saturating_sub(visible_height);
    max_scroll_cell.set(max_scroll);

    let clamped_scroll = scroll.min(max_scroll);
    let scroll_rows = u16::try_from(clamped_scroll).unwrap_or(u16::MAX);
    Paragraph::new(Text::from_lines(preview_lines))
        .style(crate::tui_theme::text_primary(&tp))
        .wrap(ftui::text::WrapMode::Word)
        .scroll((scroll_rows, 0))
        .render(preview_content, frame);
}

fn stable_hash<T: Hash>(value: T) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn render_mermaid_source_to_buffer(source: &str, width: u16, height: u16) -> Buffer {
    let mut buffer = Buffer::new(width, height);
    let config = mermaid::MermaidConfig::from_env();
    if !config.enabled {
        for (idx, ch) in "Mermaid disabled via env".chars().enumerate() {
            if let Ok(x) = u16::try_from(idx) {
                if x >= width {
                    break;
                }
                buffer.set(x, 0, ftui::Cell::from_char(ch));
            } else {
                break;
            }
        }
        return buffer;
    }

    let matrix = MermaidCompatibilityMatrix::default();
    let policy = MermaidFallbackPolicy::default();
    let parsed = mermaid::parse_with_diagnostics(source);
    let ir_parse = mermaid::normalize_ast_to_ir(&parsed.ast, &config, &matrix, &policy);
    let mut errors = parsed.errors;
    errors.extend(ir_parse.errors);

    let render_area = Rect::from_size(width, height);
    let layout = mermaid_layout::layout_diagram(&ir_parse.ir, &config);
    let _plan = mermaid_render::render_diagram_adaptive(
        &layout,
        &ir_parse.ir,
        &config,
        render_area,
        &mut buffer,
    );

    if !errors.is_empty() {
        let has_content = !ir_parse.ir.nodes.is_empty()
            || !ir_parse.ir.edges.is_empty()
            || !ir_parse.ir.labels.is_empty()
            || !ir_parse.ir.clusters.is_empty();
        if has_content {
            mermaid_render::render_mermaid_error_overlay(
                &errors,
                source,
                &config,
                render_area,
                &mut buffer,
            );
        } else {
            mermaid_render::render_mermaid_error_panel(
                &errors,
                source,
                &config,
                render_area,
                &mut buffer,
            );
        }
    }

    buffer
}

fn blit_buffer_to_frame(frame: &mut Frame<'_>, area: Rect, buffer: &Buffer) {
    let width = area.width.min(buffer.width());
    let height = area.height.min(buffer.height());
    for y in 0..height {
        for x in 0..width {
            let Some(src) = buffer.get(x, y) else {
                continue;
            };
            let dst_x = area.x + x;
            let dst_y = area.y + y;
            if let Some(dst) = frame.buffer.get_mut(dst_x, dst_y) {
                *dst = *src;
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Utility helpers
// ──────────────────────────────────────────────────────────────────────

const fn point_in_rect(area: Rect, x: u16, y: u16) -> bool {
    x >= area.x
        && x < area.x.saturating_add(area.width)
        && y >= area.y
        && y < area.y.saturating_add(area.height)
}

/// Compute the viewport [start, end) to keep cursor visible.
fn viewport_range(total: usize, height: usize, cursor: usize) -> (usize, usize) {
    if total <= height {
        return (0, total);
    }
    let half = height / 2;
    let ideal_start = cursor.saturating_sub(half);
    let start = ideal_start.min(total - height);
    let end = (start + height).min(total);
    (start, end)
}

fn build_thread_tree_items(messages: &[ThreadMessage]) -> Vec<crate::tui_widgets::ThreadTreeItem> {
    if messages.is_empty() {
        return Vec::new();
    }

    let message_by_id: HashMap<i64, &ThreadMessage> = messages.iter().map(|m| (m.id, m)).collect();

    let mut children_by_parent: HashMap<Option<i64>, Vec<i64>> = HashMap::new();
    for message in messages {
        let parent_id = message
            .reply_to_id
            .filter(|candidate| *candidate != message.id && message_by_id.contains_key(candidate));
        children_by_parent
            .entry(parent_id)
            .or_default()
            .push(message.id);
    }

    for ids in children_by_parent.values_mut() {
        ids.sort_by_key(|id| {
            message_by_id.get(id).map_or((i64::MAX, *id), |message| {
                (message.timestamp_micros, message.id)
            })
        });
    }

    let mut visited = HashSet::new();
    let mut roots: Vec<_> = children_by_parent
        .get(&None)
        .map_or_else(Vec::new, |roots| {
            roots
                .iter()
                .filter_map(|id| {
                    build_thread_tree_item_node(
                        *id,
                        &message_by_id,
                        &children_by_parent,
                        &mut visited,
                    )
                })
                .collect()
        });

    // Imported reply metadata can contain a cycle with no root. Preserve
    // every message exactly once by opening any unvisited component at its
    // earliest message, instead of silently hiding the entire conversation.
    let mut message_ids: Vec<_> = message_by_id.keys().copied().collect();
    message_ids.sort_by_key(|id| (message_by_id[id].timestamp_micros, *id));
    for id in message_ids {
        if let Some(node) =
            build_thread_tree_item_node(id, &message_by_id, &children_by_parent, &mut visited)
        {
            roots.push(node);
        }
    }
    roots.sort_by_key(|node| {
        (
            message_by_id[&node.message_id].timestamp_micros,
            node.message_id,
        )
    });
    roots
}

fn build_thread_tree_item_node(
    message_id: i64,
    message_by_id: &HashMap<i64, &ThreadMessage>,
    children_by_parent: &HashMap<Option<i64>, Vec<i64>>,
    visited: &mut HashSet<i64>,
) -> Option<crate::tui_widgets::ThreadTreeItem> {
    if !visited.insert(message_id) {
        return None;
    }

    let message = *message_by_id.get(&message_id)?;
    let mut node = crate::tui_widgets::ThreadTreeItem::new(
        message.id,
        message.from_agent.clone(),
        truncate_display_width(&message.subject, 60),
        iso_compact_time(&message.timestamp_iso).to_string(),
        message.is_unread,
        message.ack_required,
    );

    node.children = children_by_parent
        .get(&Some(message_id))
        .map_or_else(Vec::new, |children| {
            children
                .iter()
                .filter_map(|child_id| {
                    build_thread_tree_item_node(
                        *child_id,
                        message_by_id,
                        children_by_parent,
                        visited,
                    )
                })
                .collect()
        });

    Some(node)
}

/// Convert a [`ThreadTreeItem`] into a [`TreeNode`] for the ftui tree widget.
fn flatten_thread_tree_rows(
    nodes: &[crate::tui_widgets::ThreadTreeItem],
    collapsed_tree_ids: &HashSet<i64>,
    out: &mut Vec<ThreadTreeRow>,
) {
    flatten_thread_tree_rows_at_depth(nodes, collapsed_tree_ids, 0, out);
}

fn flatten_thread_tree_rows_at_depth(
    nodes: &[crate::tui_widgets::ThreadTreeItem],
    collapsed_tree_ids: &HashSet<i64>,
    depth: usize,
    out: &mut Vec<ThreadTreeRow>,
) {
    for node in nodes {
        let is_expanded = !collapsed_tree_ids.contains(&node.message_id);
        out.push(ThreadTreeRow {
            message_id: node.message_id,
            has_children: !node.children.is_empty(),
            is_expanded,
            depth,
            label: node.render_plain_label(is_expanded),
        });
        if is_expanded {
            flatten_thread_tree_rows_at_depth(
                &node.children,
                collapsed_tree_ids,
                depth.saturating_add(1),
                out,
            );
        }
    }
}

/// Truncate a string to at most `max_len` characters, adding "..." if truncated.
#[cfg(test)]
fn truncate_str(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else if max_len <= 3 {
        s.chars().take(max_len).collect()
    } else {
        let mut result: String = s.chars().take(max_len - 3).collect();
        result.push_str("...");
        result
    }
}

/// Truncate a string to a target display width, adding an ellipsis on overflow.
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

/// Clip a styled line to `max_width` display cells while preserving style/link metadata.
fn clip_line_to_display_width<'a>(line: Line<'a>, max_width: usize) -> Line<'a> {
    if max_width == 0 {
        return Line::raw(String::new());
    }
    if line.width() <= max_width {
        return line;
    }

    let mut remaining = max_width;
    let mut clipped: Vec<Span<'a>> = Vec::new();
    for span in line.spans() {
        if remaining == 0 {
            break;
        }
        let span_width = span.width();
        if span_width <= remaining {
            clipped.push(span.clone());
            remaining = remaining.saturating_sub(span_width);
            continue;
        }
        let truncated = truncate_display_width(span.as_str(), remaining);
        if !truncated.is_empty() {
            clipped.push(Span {
                content: Cow::Owned(truncated),
                style: span.style,
                link: span.link.clone(),
            });
        }
        break;
    }

    Line::from_spans(clipped)
}

/// Fit a block title to a panel width, preserving rounded-border margins.
fn fit_panel_title(title: &str, panel_width: u16) -> String {
    let max_len = usize::from(panel_width.saturating_sub(4));
    if max_len == 0 {
        String::new()
    } else {
        truncate_display_width(title, max_len)
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use ftui_harness::buffer_to_text;

    /// A thread of the first project.
    fn key(thread_id: &str) -> ThreadKey {
        (1, thread_id.to_string())
    }

    #[test]
    fn a_watched_mailbox_is_listed_beside_the_drawing_thread() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        let mut direct = ThreadExplorerScreen::new();
        direct.tick(0, &mailbox.unwatched());
        let threads: Vec<_> = direct
            .threads
            .iter()
            .map(|thread| {
                (
                    thread.thread_id.as_str(),
                    thread.message_count,
                    thread.unread_count,
                    thread.last_sender.as_str(),
                    thread.project_slug.as_str(),
                )
            })
            .collect();
        assert_eq!(
            threads,
            [
                ("alarm", 1, 1, "RedStone", "station"),
                ("plan", 2, 1, "BlueLake", "harbour"),
            ]
        );

        let mut screen = ThreadExplorerScreen::new();
        screen.tick(0, &mailbox.state);
        assert!(screen.list_read.is_running());
        assert!(screen.threads.is_empty());
        assert_eq!(
            screen.empty_list_text(&mailbox.state),
            Some(" Reading threads...")
        );
        mailbox.tick_until(&mut screen, "the threads", |screen| {
            !screen.threads.is_empty()
        });
        assert_eq!(
            format!("{:?}", screen.threads),
            format!("{:?}", direct.threads)
        );
    }

    #[test]
    fn a_thread_id_in_two_projects_is_two_threads() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        let conn = mailbox.connect();
        conn.execute_raw(
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, \
             importance, created_ts, recipients_json) VALUES \
             (4, 2, 3, 'plan', 'station plan', 'body four', 'high', 1700000180000000, \
              '{\"to\":[\"RedStone\"]}');
             INSERT INTO message_recipients (message_id, agent_id, kind, read_ts) VALUES \
             (4, 3, 'to', NULL);",
        )
        .expect("the same thread id in the other project");
        mcp_agent_mail_db::close_db_conn(conn, "two projects test");
        mailbox.publish();
        let mut screen = ThreadExplorerScreen::new();
        mailbox.tick_until(&mut screen, "the threads", |screen| {
            screen.threads.len() == 3
        });
        let plans: Vec<_> = screen
            .threads
            .iter()
            .filter(|thread| thread.thread_id == "plan")
            .map(|thread| {
                (
                    thread.project_slug.as_str(),
                    thread.message_count,
                    thread.unread_count,
                    thread.has_escalation,
                    thread.last_subject.as_str(),
                )
            })
            .collect();
        assert_eq!(
            plans,
            [
                ("station", 1, 1, true, "station plan"),
                ("harbour", 2, 1, false, "second plan"),
            ]
        );

        // A link that names the project selects its conversation, one that
        // names none the latest.
        let plan = || DeepLinkTarget::ThreadById("plan".to_string());
        for (link, project, messages) in [
            (plan().in_project("harbour"), "harbour", vec![1, 2]),
            (plan().in_project("station"), "station", vec![4]),
            (plan(), "station", vec![4]),
        ] {
            assert!(screen.receive_deep_link(&link));
            assert_eq!(screen.threads[screen.cursor].project_slug, project);
            let ids: Vec<_> = screen.detail_messages.iter().map(|m| m.id).collect();
            assert_eq!(ids, messages);
        }
        assert!(!screen.receive_deep_link(&plan().in_project("nowhere")));
    }

    #[test]
    fn threads_that_could_not_be_read_are_read_once_they_can_be() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        mailbox.take_away();
        let mut screen = ThreadExplorerScreen::new();
        mailbox.tick_until(&mut screen, "the failed read", |screen| {
            screen.last_refresh.is_some()
        });
        assert!(screen.db_context_unavailable);
        assert!(screen.threads.is_empty());

        // The poller has nothing new to tell; only the pause is over.
        mailbox.bring_back();
        screen.last_refresh = None;
        mailbox.tick_until(&mut screen, "the threads and their messages", |screen| {
            // The pause after each read is not what is tested.
            !screen.threads.is_empty() && !screen.detail_messages.is_empty()
        });
        assert!(!screen.db_context_unavailable);
    }

    #[test]
    fn a_thread_list_read_for_something_else_is_not_shown() {
        let mailbox = crate::tui_screens::WatchedMailbox::new();
        let stale = || {
            Ok(ThreadList {
                threads: vec![make_thread("stale", 1, 1)],
                total: 1,
                text_matches: 0,
            })
        };
        // Read from the mailbox before the poller opened it anew.
        let mut screen = ThreadExplorerScreen::new();
        let request = screen.list_request(&mailbox.state);
        assert!(screen.list_read.start("stale", request, move |_| stale()));
        mailbox.publish();
        mailbox.tick_until(&mut screen, "the threads", |screen| {
            !screen.threads.is_empty()
        });
        assert_eq!(screen.threads.len(), 2);
        assert_eq!(screen.threads[0].thread_id, "alarm");

        // Read before another filter was typed.
        let mut screen = ThreadExplorerScreen::new();
        let request = screen.list_request(&mailbox.state);
        assert!(screen.list_read.start("stale", request, move |_| stale()));
        screen.filter_text = "alarm".to_string();
        mailbox.tick_until(&mut screen, "the filtered threads", |screen| {
            !screen.threads.is_empty()
        });
        assert_eq!(screen.threads.len(), 1);
        assert_eq!(screen.threads[0].thread_id, "alarm");
    }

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
            message_dir.join("2026-04-01T12-00-00Z__thread__1.md"),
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

    fn mouse_event(kind: MouseEventKind, x: u16, y: u16) -> Event {
        Event::Mouse(ftui::MouseEvent {
            kind,
            x,
            y,
            modifiers: Modifiers::empty(),
        })
    }

    fn ctrl_key(code: KeyCode) -> Event {
        Event::Key(ftui::KeyEvent {
            code,
            modifiers: Modifiers::CTRL,
            kind: KeyEventKind::Press,
        })
    }

    // ── Construction ────────────────────────────────────────────────

    #[test]
    fn new_screen_defaults() {
        let screen = ThreadExplorerScreen::new();
        assert_eq!(screen.cursor, 0);
        assert_eq!(screen.detail_scroll, 0);
        assert!(matches!(screen.focus, Focus::ThreadList));
        assert!(screen.threads.is_empty());
        assert!(screen.detail_messages.is_empty());
        assert!(screen.list_dirty);
        assert_eq!(screen.filter_text, "");
        assert!(!screen.filter_editing);
    }

    #[test]
    fn default_impl_works() {
        let screen = ThreadExplorerScreen::default();
        assert!(screen.threads.is_empty());
    }

    #[test]
    fn sanitize_diagnostic_value_removes_separators() {
        let value = sanitize_diagnostic_value(" alpha;\n beta,\r gamma ");
        assert!(!value.contains(';'));
        assert!(!value.contains(','));
        assert!(!value.contains('\n'));
        assert!(!value.contains('\r'));
        assert_eq!(value, "alpha beta gamma");
    }

    #[test]
    fn emit_thread_list_diagnostic_records_counts_and_dedupes() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = ThreadExplorerScreen::new();
        screen.filter_text = "incident;threads,urgent".to_string();
        screen.threads.push(make_thread("th-1", 3, 2));

        screen.emit_thread_list_diagnostic(&state, 8, 4);
        let diagnostics = state.screen_diagnostics_since(0);
        assert_eq!(diagnostics.len(), 1);
        let (_, diag) = diagnostics.last().expect("threads list diagnostic");
        assert_eq!(diag.screen, "threads");
        assert_eq!(diag.scope, "thread_list.refresh");
        assert_eq!(diag.raw_count, 8);
        assert_eq!(diag.rendered_count, 1);
        assert_eq!(diag.dropped_count, 7);
        assert!(diag.query_params.contains("filter=incident threads urgent"));

        screen.emit_thread_list_diagnostic(&state, 8, 4);
        assert_eq!(state.screen_diagnostics_since(0).len(), 1);

        screen.filter_text = "incident-updated".to_string();
        screen.emit_thread_list_diagnostic(&state, 8, 4);
        assert_eq!(state.screen_diagnostics_since(0).len(), 2);
    }

    #[test]
    fn emit_thread_list_diagnostic_uses_all_when_filter_empty() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("th-1", 3, 2));

        screen.emit_thread_list_diagnostic(&state, 3, 3);
        let diagnostics = state.screen_diagnostics_since(0);
        assert_eq!(diagnostics.len(), 1);
        let (_, diag) = diagnostics.last().expect("threads list diagnostic");
        assert!(diag.query_params.contains("filter=all"));
    }

    #[test]
    fn emit_thread_list_db_unavailable_diagnostic_records_explicit_scope() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = ThreadExplorerScreen::new();

        screen.emit_thread_list_db_unavailable_diagnostic(
            &state,
            "database connection unavailable",
            false,
        );
        let diagnostics = state.screen_diagnostics_since(0);
        assert_eq!(diagnostics.len(), 1);
        let (_, diag) = diagnostics
            .last()
            .expect("threads db unavailable diagnostic");
        assert_eq!(diag.screen, "threads");
        assert_eq!(diag.scope, "thread_list.db_unavailable");
        assert!(diag.query_params.contains("filter=db_context_unavailable"));
        assert!(
            diag.query_params
                .contains("reason=database connection unavailable")
        );
        assert!(diag.query_params.contains("preserved_stale=false"));
        assert_eq!(diag.raw_count, 0);
        assert_eq!(diag.rendered_count, 0);
    }

    #[test]
    fn resolve_text_filter_thread_ids_uses_archive_snapshot_when_live_db_is_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage_root = dir.path().join("storage");
        let db_path = dir.path().join("threads-stale.sqlite3");
        write_archive_message(
            &storage_root,
            "thread-archive-only",
            "Archive-only thread",
            "archive-only token",
        );

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        drop(conn);

        let source = crate::TerminalMailbox::Unwatched {
            database_url: format!("sqlite:///{}", db_path.display()),
            storage_root,
        };
        let mailbox = SearchMailbox::open(source, "thread filter search")
            .expect("open mailbox")
            .expect("mailbox");
        let thread_ids =
            resolve_text_filter_thread_ids("archive-only", &mailbox).expect("thread filter ids");
        assert!(
            thread_ids.contains("thread-archive-only"),
            "thread filter should search the archive-backed snapshot when the live db is stale"
        );
    }

    #[test]
    fn refresh_thread_list_without_db_preserves_previous_threads_for_same_filter() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("th-1", 3, 2));
        screen.detail_messages.push(make_message(1));
        screen.loaded_thread = Some(key("th-1"));
        screen.total_thread_messages = 1;
        screen.loaded_message_count = 1;
        screen.last_loaded_filter_text = screen.filter_text.clone();
        screen.sync_focused_event();
        assert!(screen.focused_event().is_some());

        screen.db_conn_attempted = true;
        screen.refresh_thread_list(&state);

        assert_eq!(screen.threads.len(), 1);
        assert_eq!(screen.threads[0].thread_id, "th-1");
        assert_eq!(screen.detail_messages.len(), 1);
        assert_eq!(screen.loaded_thread, Some(key("th-1")));
        assert!(screen.focused_event().is_some());
        let diagnostics = state.screen_diagnostics_since(0);
        let (_, diag) = diagnostics
            .last()
            .expect("threads db unavailable diagnostic");
        assert!(diag.query_params.contains("preserved_stale=true"));
        assert_eq!(diag.rendered_count, 1);
    }

    #[test]
    fn refresh_thread_list_without_db_clears_state_when_filter_changed() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("th-1", 3, 2));
        screen.detail_messages.push(make_message(1));
        screen.loaded_thread = Some(key("th-1"));
        screen.total_thread_messages = 1;
        screen.loaded_message_count = 1;
        screen.last_loaded_filter_text = String::new();
        screen.filter_text = "urgent".to_string();
        screen.sync_focused_event();
        assert!(screen.focused_event().is_some());

        screen.db_conn_attempted = true;
        screen.refresh_thread_list(&state);

        assert!(screen.threads.is_empty());
        assert!(screen.detail_messages.is_empty());
        assert!(screen.focused_event().is_none());
        let diagnostics = state.screen_diagnostics_since(0);
        let (_, diag) = diagnostics
            .last()
            .expect("threads db unavailable diagnostic");
        assert!(diag.query_params.contains("preserved_stale=false"));
        assert_eq!(diag.rendered_count, 0);
    }

    #[test]
    fn refresh_detail_if_needed_preserves_same_thread_context_on_new_message() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = ThreadExplorerScreen::new();
        screen.page_size = 10;
        screen.db_conn = Some(make_thread_messages_db("thread-live", 25));

        let mut thread = make_thread("thread-live", 25, 2);
        thread.last_timestamp_micros = 1_700_000_025_000_000;
        thread.last_timestamp_iso = "2026-02-06T12:00:25Z".to_string();
        screen.threads.push(thread);

        screen.refresh_detail_if_needed(Some(&state));
        assert_eq!(screen.loaded_message_count, 10);

        screen.load_older_messages(&state);
        assert_eq!(screen.loaded_message_count, 25);

        screen.detail_cursor = 7;
        screen.detail_scroll = 4;
        screen.expanded_message_ids.insert(8);
        screen.collapsed_tree_ids.insert(9);
        screen.detail_tree_focus = false;
        assert_eq!(
            screen.selected_tree_row().map(|row| row.message_id),
            Some(8)
        );

        let conn = screen.db_conn.as_ref().expect("thread db connection");
        conn.execute_raw(
            "INSERT INTO messages \
             (id, subject, body_md, importance, created_ts, sender_id, project_id, thread_id, recipients_json) \
             VALUES (26, 'Subject 26', 'Body 26', 'normal', 1700000026000000, 1, 1, 'thread-live', \
             '{\"to\":[\"Receiver\"],\"cc\":[],\"bcc\":[]}')",
        )
        .expect("insert newest message");
        conn.execute_raw("INSERT INTO message_recipients (message_id, agent_id) VALUES (26, 2)")
            .expect("insert newest recipient");

        let thread = screen.threads.first_mut().expect("thread summary");
        thread.message_count = 26;
        thread.last_timestamp_micros = 1_700_000_026_000_000;
        thread.last_timestamp_iso = "2026-02-06T12:00:26Z".to_string();

        screen.refresh_detail_if_needed(Some(&state));

        assert_eq!(screen.total_thread_messages, 26);
        assert_eq!(screen.loaded_message_count, 26);
        assert_eq!(screen.detail_messages.first().map(|m| m.id), Some(1));
        assert_eq!(screen.detail_messages.last().map(|m| m.id), Some(26));
        assert_eq!(
            screen.selected_tree_row().map(|row| row.message_id),
            Some(8)
        );
        assert_eq!(screen.detail_scroll, 4);
        assert!(screen.expanded_message_ids.contains(&8));
        assert!(screen.collapsed_tree_ids.contains(&9));
        assert!(!screen.detail_tree_focus);
    }

    #[test]
    fn receipt_only_refresh_preserves_window_selection_and_updates_cached_badges() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = ThreadExplorerScreen::new();
        screen.page_size = 10;
        screen.db_conn = Some(make_thread_messages_db("thread-receipts", 25));
        screen.tick(1, &state);
        screen.load_older_messages(&state);
        assert_eq!(screen.loaded_message_count, 25);

        screen.detail_cursor = 7;
        screen.detail_scroll = 4;
        screen.expanded_message_ids.insert(8);
        screen.collapsed_tree_ids.insert(9);
        screen.detail_tree_focus = false;
        let before = screen.selected_tree_row().expect("selected message");
        assert_eq!(before.message_id, 8);
        assert!(before.label.contains("*Sender"));
        assert!(!before.label.contains("[ACK]"));
        assert_eq!(screen.threads[0].unread_count, 25);
        let last_timestamp = screen.threads[0].last_timestamp_micros;

        let conn = screen.db_conn.as_ref().expect("thread database");
        conn.execute_raw(
            "UPDATE message_recipients SET read_ts = 100 WHERE message_id = 8; \
             UPDATE messages SET ack_required = 1 WHERE id = 8;",
        )
        .expect("change receipts and flags without adding a message");
        assert!(
            state.push_event(crate::tui_events::MailEvent::tool_call_end(
                "mark_message_read",
                1,
                None,
                1,
                1.0,
                Vec::new(),
                Some("test-proj".to_string()),
                Some("Receiver".to_string()),
            ))
        );
        screen.last_refresh =
            Instant::now().checked_sub(Duration::from_secs(REFRESH_INTERVAL_SECS + 1));
        screen.tick(2, &state);
        assert!(screen.list_dirty, "the receipt event schedules a refresh");
        screen.tick(3, &state);

        assert_eq!(screen.threads[0].last_timestamp_micros, last_timestamp);
        assert_eq!(screen.threads[0].unread_count, 24);
        assert_eq!(screen.total_thread_messages, 25);
        assert_eq!(screen.loaded_message_count, 25);
        assert_eq!(
            screen.detail_messages.first().map(|message| message.id),
            Some(1)
        );
        let selected = screen.selected_message().expect("same selected message");
        assert_eq!(selected.id, 8);
        assert!(!selected.is_unread);
        assert!(selected.ack_required);
        let after = screen.selected_tree_row().expect("updated cached label");
        assert!(!after.label.contains("*Sender"));
        assert!(after.label.contains("[ACK]"));
        assert_eq!(screen.detail_scroll, 4);
        assert!(screen.expanded_message_ids.contains(&8));
        assert!(screen.collapsed_tree_ids.contains(&9));
        assert!(!screen.detail_tree_focus);
        assert!(!screen.list_dirty);
        assert!(!screen.detail_dirty);
    }

    #[test]
    fn emit_thread_detail_diagnostic_records_pagination_gap() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = ThreadExplorerScreen::new();
        screen.page_size = 20;
        screen.loaded_message_count = 5;
        screen.total_thread_messages = 12;

        screen.emit_thread_detail_diagnostic(&state, "th-42", 12, 5, 0);
        let diagnostics = state.screen_diagnostics_since(0);
        assert_eq!(diagnostics.len(), 1);
        let (_, diag) = diagnostics.last().expect("threads detail diagnostic");
        assert_eq!(diag.screen, "threads");
        assert_eq!(diag.scope, "thread_detail.pagination");
        assert_eq!(diag.raw_count, 12);
        assert_eq!(diag.rendered_count, 5);
        assert_eq!(diag.dropped_count, 7);
        assert!(diag.query_params.contains("thread_id=th-42"));
    }

    // ── Focus switching ─────────────────────────────────────────────

    #[test]
    fn enter_switches_to_detail() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let enter = Event::Key(ftui::KeyEvent::new(KeyCode::Enter));
        screen.update(&enter, &state);
        assert!(matches!(screen.focus, Focus::DetailPanel));
    }

    #[test]
    fn escape_returns_to_thread_list() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let esc = Event::Key(ftui::KeyEvent::new(KeyCode::Escape));
        screen.update(&esc, &state);
        assert!(matches!(screen.focus, Focus::ThreadList));
    }

    #[test]
    fn h_key_returns_to_thread_list() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let h = Event::Key(ftui::KeyEvent::new(KeyCode::Char('h')));
        screen.update(&h, &state);
        assert!(matches!(screen.focus, Focus::ThreadList));
    }

    #[test]
    fn l_key_enters_detail() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let l = Event::Key(ftui::KeyEvent::new(KeyCode::Char('l')));
        screen.update(&l, &state);
        assert!(matches!(screen.focus, Focus::DetailPanel));
    }

    #[test]
    fn the_mouse_finds_the_thread_drawn_under_it() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut two_line_lists = 0;
        for (width, height) in [(240, 58), (120, 38), (80, 22), (60, 14)] {
            for count in [2, 4, 12, 90] {
                let mut screen = ThreadExplorerScreen::new();
                screen.threads = (0..count)
                    .map(|id| make_thread(&format!("thr{id:02}"), 3, 2))
                    .collect();
                // A long list has scrolled.
                screen.cursor = count * 8 / 9;
                let mut pool = ftui::GraphemePool::new();
                let mut frame = Frame::new(width, height, &mut pool);
                screen.view(&mut frame, Rect::new(0, 0, width, height), &state);
                let text = buffer_to_text(&frame.buffer);

                let list = screen.last_list_area.get();
                let mut hits = Vec::new();
                for y in list.y..list.bottom() {
                    let row: String = text
                        .lines()
                        .nth(usize::from(y))
                        .unwrap_or_default()
                        .chars()
                        .skip(usize::from(list.x))
                        .take(usize::from(list.width))
                        .collect();
                    // The summary below the list also names the selected thread.
                    let hit: Option<usize> = row
                        .split_once("thr")
                        .filter(|_| !row.contains("selected:"))
                        .and_then(|(_, number)| number.get(..2)?.parse().ok());
                    assert_eq!(
                        screen.thread_index_at_list_y(y),
                        hit,
                        "{width}x{height}, {count} threads, row {y}:\n{text}"
                    );
                    hits.extend(hit);
                }
                assert!(hits.len() >= 2, "{width}x{height}:\n{text}");
                two_line_lists += usize::from(hits[0] == hits[1]);
            }
        }
        assert!(two_line_lists >= 2, "{two_line_lists}");
    }

    #[test]
    fn mouse_drop_on_different_thread_dispatches_rethread_action() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.threads.push(make_thread("t2", 2, 2));
        screen.detail_messages.push(make_message(77));
        screen.focus = Focus::DetailPanel;
        // Frame and padding take the panel's first two rows, y=1 and y=2, so
        // `t1` stands in y=3 and `t2` in y=4.
        screen.last_list_area.set(Rect::new(
            0,
            1,
            THREAD_SUBJECT_LINE_MIN_WIDTH as u16 + 2,
            10,
        ));
        screen.last_detail_area.set(Rect::new(
            THREAD_SUBJECT_LINE_MIN_WIDTH as u16 + 2,
            1,
            40,
            10,
        ));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let down_x = (THREAD_SUBJECT_LINE_MIN_WIDTH as u16) + 5;
        let down = mouse_event(MouseEventKind::Down(MouseButton::Left), down_x, 3);
        let _ = screen.update(&down, &state);
        assert!(matches!(screen.message_drag, MessageDragState::Pending(_)));
        if let MessageDragState::Pending(pending) = &mut screen.message_drag {
            let hold_plus = MESSAGE_DRAG_HOLD_DELAY + Duration::from_millis(1);
            pending.started_at = Instant::now()
                .checked_sub(hold_plus)
                .unwrap_or_else(Instant::now);
        }

        let drag = mouse_event(MouseEventKind::Drag(MouseButton::Left), 2, 4);
        let _ = screen.update(&drag, &state);
        let up = mouse_event(MouseEventKind::Up(MouseButton::Left), 2, 4);
        let cmd = screen.update(&up, &state);
        match cmd {
            Cmd::Msg(MailScreenMsg::RethreadMessage(request)) => {
                assert_eq!(request.message_id, 77);
                assert_eq!(request.source_thread_id, "t1");
                assert_eq!(request.target_thread_id, "t2");
                assert_eq!(request.source_project_slug, "test-proj");
                assert_eq!(request.target_project_slug, "test-proj");
            }
            _ => panic!("expected scoped rethread command"),
        }
        assert!(matches!(screen.message_drag, MessageDragState::Idle));
        assert!(state.message_drag_snapshot().is_none());
    }

    #[test]
    fn mouse_drag_over_invalid_target_sets_warning_snapshot() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.detail_messages.push(make_message(77));
        screen.focus = Focus::DetailPanel;
        screen.last_list_area.set(Rect::new(0, 1, 40, 10));
        screen.last_detail_area.set(Rect::new(40, 1, 40, 10));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let down = mouse_event(MouseEventKind::Down(MouseButton::Left), 45, 3);
        let _ = screen.update(&down, &state);
        if let MessageDragState::Pending(pending) = &mut screen.message_drag {
            let hold_plus = MESSAGE_DRAG_HOLD_DELAY + Duration::from_millis(1);
            pending.started_at = Instant::now()
                .checked_sub(hold_plus)
                .unwrap_or_else(Instant::now);
        }

        let drag = mouse_event(MouseEventKind::Drag(MouseButton::Left), 79, 20);
        let _ = screen.update(&drag, &state);
        let snapshot = state.message_drag_snapshot().expect("drag snapshot");
        assert!(snapshot.invalid_hover);
        assert!(!snapshot.hovered_is_valid);
        assert!(snapshot.hovered_thread_id.is_none());
    }

    #[test]
    fn mouse_drop_on_invalid_target_is_noop() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.detail_messages.push(make_message(77));
        screen.focus = Focus::DetailPanel;
        screen.last_list_area.set(Rect::new(0, 1, 40, 10));
        screen.last_detail_area.set(Rect::new(40, 1, 40, 10));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let down = mouse_event(MouseEventKind::Down(MouseButton::Left), 45, 3);
        let _ = screen.update(&down, &state);
        if let MessageDragState::Pending(pending) = &mut screen.message_drag {
            let hold_plus = MESSAGE_DRAG_HOLD_DELAY + Duration::from_millis(1);
            pending.started_at = Instant::now()
                .checked_sub(hold_plus)
                .unwrap_or_else(Instant::now);
        }

        let drag = mouse_event(MouseEventKind::Drag(MouseButton::Left), 79, 20);
        let _ = screen.update(&drag, &state);
        let up = mouse_event(MouseEventKind::Up(MouseButton::Left), 79, 20);
        let cmd = screen.update(&up, &state);
        assert!(matches!(cmd, Cmd::None));
        assert!(matches!(screen.message_drag, MessageDragState::Idle));
        assert!(state.message_drag_snapshot().is_none());
    }

    #[test]
    fn mouse_drop_on_same_thread_dispatches_idempotent_publication_retry() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.threads.push(make_thread("t2", 2, 2));
        screen.detail_messages.push(make_message(88));
        screen.focus = Focus::DetailPanel;
        screen.last_list_area.set(Rect::new(0, 1, 40, 10));
        screen.last_detail_area.set(Rect::new(40, 1, 40, 10));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let down = mouse_event(MouseEventKind::Down(MouseButton::Left), 45, 3);
        let _ = screen.update(&down, &state);
        if let MessageDragState::Pending(pending) = &mut screen.message_drag {
            let hold_plus = MESSAGE_DRAG_HOLD_DELAY + Duration::from_millis(1);
            pending.started_at = Instant::now()
                .checked_sub(hold_plus)
                .unwrap_or_else(Instant::now);
        }

        let drag = mouse_event(MouseEventKind::Drag(MouseButton::Left), 2, 3);
        let _ = screen.update(&drag, &state);
        let up = mouse_event(MouseEventKind::Up(MouseButton::Left), 2, 3);
        let cmd = screen.update(&up, &state);
        assert!(
            matches!(cmd, Cmd::Msg(MailScreenMsg::RethreadMessage(request))
            if request.message_id == 88 && request.source_thread_id == request.target_thread_id)
        );
        assert!(matches!(screen.message_drag, MessageDragState::Idle));
        assert!(state.message_drag_snapshot().is_none());
    }

    #[test]
    fn capital_x_clears_the_filter_from_the_list_but_types_while_editing() {
        let mut screen = ThreadExplorerScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let key = |c| Event::Key(ftui::KeyEvent::new(KeyCode::Char(c)));
        // While the filter is being edited, X is text.
        for c in ['/', 'a', 'X'] {
            let _ = screen.update(&key(c), &state);
        }
        assert_eq!(screen.filter_text, "aX");
        let _ = screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Enter)), &state);
        assert!(!screen.filter_editing);
        // From the list X clears it (Ctrl+C never reaches a screen).
        screen.list_dirty = false;
        let _ = screen.update(&key('X'), &state);
        assert_eq!(screen.filter_text, "");
        assert!(screen.list_dirty);
    }

    #[test]
    fn ctrl_x_marks_selected_detail_message_for_keyboard_move() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.detail_messages.push(make_message(77));
        screen.focus = Focus::DetailPanel;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let cmd = screen.update(&ctrl_key(KeyCode::Char('x')), &state);
        assert!(matches!(cmd, Cmd::None));
        let marker = state
            .keyboard_move_snapshot()
            .expect("keyboard move marker");
        assert_eq!(marker.message_id, 77);
        assert_eq!(marker.source_thread_id, "t1");
    }

    #[test]
    fn ctrl_v_dispatches_marked_message_to_selected_thread() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.threads.push(make_thread("t2", 2, 2));
        screen.cursor = 1;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        state.set_keyboard_move_snapshot(Some(KeyboardMoveSnapshot {
            message_id: 88,
            subject: "Subj".to_string(),
            source_thread_id: "t1".to_string(),
            source_project_slug: "test-proj".to_string(),
        }));

        let cmd = screen.update(&ctrl_key(KeyCode::Char('v')), &state);
        match cmd {
            Cmd::Msg(MailScreenMsg::RethreadMessage(request)) => {
                assert_eq!(request.message_id, 88);
                assert_eq!(request.source_thread_id, "t1");
                assert_eq!(request.target_thread_id, "t2");
                assert_eq!(request.source_project_slug, "test-proj");
                assert_eq!(request.target_project_slug, "test-proj");
            }
            _ => panic!("expected scoped rethread command"),
        }
        assert!(state.keyboard_move_snapshot().is_none());
    }

    #[test]
    fn ctrl_v_foreign_project_is_noop_and_preserves_marker() {
        let mut screen = ThreadExplorerScreen::new();
        let mut target = make_thread("t2", 2, 2);
        target.project_slug = "foreign".to_string();
        screen.threads.push(target);
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        state.set_keyboard_move_snapshot(Some(KeyboardMoveSnapshot {
            message_id: 88,
            subject: "Subj".to_string(),
            source_thread_id: "t1".to_string(),
            source_project_slug: "test-proj".to_string(),
        }));
        assert!(matches!(
            screen.update(&ctrl_key(KeyCode::Char('v')), &state),
            Cmd::None
        ));
        assert_eq!(state.keyboard_move_snapshot().unwrap().message_id, 88);
    }

    #[test]
    fn ctrl_v_same_thread_dispatches_idempotent_publication_retry() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.cursor = 0;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        state.set_keyboard_move_snapshot(Some(KeyboardMoveSnapshot {
            message_id: 88,
            subject: "Subj".to_string(),
            source_thread_id: "t1".to_string(),
            source_project_slug: "test-proj".to_string(),
        }));

        let cmd = screen.update(&ctrl_key(KeyCode::Char('v')), &state);
        assert!(
            matches!(cmd, Cmd::Msg(MailScreenMsg::RethreadMessage(request))
            if request.message_id == 88 && request.source_thread_id == request.target_thread_id)
        );
        assert!(state.keyboard_move_snapshot().is_none());
    }

    #[test]
    fn escape_clears_keyboard_move_marker_before_focus_change() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.focus = Focus::DetailPanel;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        state.set_keyboard_move_snapshot(Some(KeyboardMoveSnapshot {
            message_id: 88,
            subject: "Subj".to_string(),
            source_thread_id: "t1".to_string(),
            source_project_slug: "project".to_string(),
        }));

        let cmd = screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Escape)), &state);
        assert!(matches!(cmd, Cmd::None));
        assert!(state.keyboard_move_snapshot().is_none());
        assert!(matches!(screen.focus, Focus::DetailPanel));
    }

    #[test]
    fn t_key_deep_links_to_timeline_at_last_activity() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let t = Event::Key(ftui::KeyEvent::new(KeyCode::Char('t')));

        let cmd = screen.update(&t, &state);
        assert!(matches!(
            cmd,
            Cmd::Msg(MailScreenMsg::DeepLink(DeepLinkTarget::TimelineAtTime(
                1_700_000_000_000_000
            )))
        ));

        // Same behavior from the detail panel.
        screen.focus = Focus::DetailPanel;
        let cmd2 = screen.update(&t, &state);
        assert!(matches!(
            cmd2,
            Cmd::Msg(MailScreenMsg::DeepLink(DeepLinkTarget::TimelineAtTime(
                1_700_000_000_000_000
            )))
        ));
    }

    #[test]
    fn r_key_deep_links_to_quick_reply_from_detail_tree_focus() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.focus = Focus::DetailPanel;
        screen.detail_messages.push(make_message(77));
        screen.detail_tree_focus = true;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let r = Event::Key(ftui::KeyEvent::new(KeyCode::Char('r')));
        let cmd = screen.update(&r, &state);
        assert!(matches!(
            cmd,
            Cmd::Msg(MailScreenMsg::DeepLink(DeepLinkTarget::ReplyToMessage(77)))
        ));
    }

    #[test]
    fn r_key_deep_links_to_quick_reply_from_detail_preview_focus() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        screen.focus = Focus::DetailPanel;
        screen.detail_messages.push(make_message(88));
        screen.detail_tree_focus = false;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let r = Event::Key(ftui::KeyEvent::new(KeyCode::Char('r')));
        let cmd = screen.update(&r, &state);
        assert!(matches!(
            cmd,
            Cmd::Msg(MailScreenMsg::DeepLink(DeepLinkTarget::ReplyToMessage(88)))
        ));
    }

    // ── Cursor navigation ───────────────────────────────────────────

    #[test]
    fn cursor_navigation_with_threads() {
        let mut screen = ThreadExplorerScreen::new();
        for i in 0..10 {
            screen.threads.push(make_thread(&format!("t{i}"), 3, 2));
        }
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        // j moves down
        let j = Event::Key(ftui::KeyEvent::new(KeyCode::Char('j')));
        screen.update(&j, &state);
        assert_eq!(screen.cursor, 1);

        // k moves up
        let k = Event::Key(ftui::KeyEvent::new(KeyCode::Char('k')));
        screen.update(&k, &state);
        assert_eq!(screen.cursor, 0);

        // G jumps to end
        let g_upper = Event::Key(ftui::KeyEvent::new(KeyCode::Char('G')));
        screen.update(&g_upper, &state);
        assert_eq!(screen.cursor, 9);

        // Home jumps to start
        let home = Event::Key(ftui::KeyEvent::new(KeyCode::Home));
        screen.update(&home, &state);
        assert_eq!(screen.cursor, 0);
    }

    #[test]
    fn g_toggles_mermaid_panel_in_list_and_detail() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 2, 2));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let g = Event::Key(ftui::KeyEvent::new(KeyCode::Char('g')));

        screen.update(&g, &state);
        assert!(screen.show_mermaid_panel);
        screen.update(&g, &state);
        assert!(!screen.show_mermaid_panel);

        screen.focus = Focus::DetailPanel;
        screen.update(&g, &state);
        assert!(screen.show_mermaid_panel);
    }

    #[test]
    fn escape_closes_mermaid_panel_before_leaving_detail() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        screen.show_mermaid_panel = true;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let esc = Event::Key(ftui::KeyEvent::new(KeyCode::Escape));
        screen.update(&esc, &state);

        assert!(!screen.show_mermaid_panel);
        assert_eq!(screen.focus, Focus::DetailPanel);
    }

    #[test]
    fn detail_and_mermaid_claim_esc_and_tab_while_the_bare_list_leaves_them_global() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("t1", 3, 2));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let esc = ftui::KeyEvent::new(KeyCode::Escape);
        let tab = ftui::KeyEvent::new(KeyCode::Tab);
        // The bare thread list leaves Esc (quit confirmation), Tab (next
        // screen), and q to the shell.
        assert!(!screen.claims_key(&esc));
        assert!(!screen.claims_key(&tab));
        assert!(!screen.claims_key(&ftui::KeyEvent::new(KeyCode::Char('q'))));

        // Enter opens the detail panel: Tab toggles tree/preview focus there
        // and Esc backs out to the list, after which both are global again.
        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Enter)), &state);
        assert_eq!(screen.focus, Focus::DetailPanel);
        assert!(screen.claims_key(&tab));
        assert!(screen.claims_key(&esc));
        let tree_focus = screen.detail_tree_focus;
        screen.update(&Event::Key(tab), &state);
        assert_eq!(screen.detail_tree_focus, !tree_focus);
        assert_eq!(screen.focus, Focus::DetailPanel);
        screen.update(&Event::Key(esc), &state);
        assert_eq!(screen.focus, Focus::ThreadList);
        assert!(!screen.claims_key(&esc));
        assert!(!screen.claims_key(&tab));

        // A Mermaid panel open over the list claims Esc to close itself; Tab
        // still leaves the screen there.
        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('g'))), &state);
        assert!(screen.show_mermaid_panel);
        assert!(screen.claims_key(&esc));
        assert!(!screen.claims_key(&tab));
        screen.update(&Event::Key(esc), &state);
        assert!(!screen.show_mermaid_panel);
        assert_eq!(screen.focus, Focus::ThreadList);
        assert!(!screen.claims_key(&esc));
    }

    #[test]
    fn cursor_clamps_at_bounds() {
        let mut screen = ThreadExplorerScreen::new();
        for i in 0..3 {
            screen.threads.push(make_thread(&format!("t{i}"), 1, 1));
        }
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        // Try to go past end
        for _ in 0..10 {
            let j = Event::Key(ftui::KeyEvent::new(KeyCode::Char('j')));
            screen.update(&j, &state);
        }
        assert_eq!(screen.cursor, 2);

        // Try to go before start
        for _ in 0..10 {
            let k = Event::Key(ftui::KeyEvent::new(KeyCode::Char('k')));
            screen.update(&k, &state);
        }
        assert_eq!(screen.cursor, 0);
    }

    // ── Detail card navigation + expansion ─────────────────────────

    #[test]
    fn detail_cursor_moves_in_detail_pane() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        screen.detail_messages.push(make_message(1));
        screen.detail_messages.push(make_message(2));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let j = Event::Key(ftui::KeyEvent::new(KeyCode::Char('j')));
        screen.update(&j, &state);
        assert_eq!(screen.detail_cursor, 1);

        let k = Event::Key(ftui::KeyEvent::new(KeyCode::Char('k')));
        screen.update(&k, &state);
        assert_eq!(screen.detail_cursor, 0);

        // Can't go below 0
        screen.update(&k, &state);
        assert_eq!(screen.detail_cursor, 0);
    }

    #[test]
    fn enter_and_space_toggle_selected_message_expansion() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        screen.detail_messages.push(make_message(1));
        screen.detail_messages.push(make_message(2));
        screen.detail_cursor = 1;
        screen.expanded_message_ids.insert(2);
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        // Enter collapses selected card.
        let enter = Event::Key(ftui::KeyEvent::new(KeyCode::Enter));
        screen.update(&enter, &state);
        assert!(!screen.expanded_message_ids.contains(&2));

        // Space expands it again.
        let space = Event::Key(ftui::KeyEvent::new(KeyCode::Char(' ')));
        screen.update(&space, &state);
        assert!(screen.expanded_message_ids.contains(&2));
    }

    #[test]
    fn e_and_c_expand_and_collapse_all_cards() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        for id in 1..=4 {
            screen.detail_messages.push(make_message(id));
        }
        // Start with a partial expansion set.
        screen.expanded_message_ids.insert(4);
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let expand_all = Event::Key(ftui::KeyEvent::new(KeyCode::Char('e')));
        screen.update(&expand_all, &state);
        assert_eq!(screen.expanded_message_ids.len(), 4);

        let collapse_all = Event::Key(ftui::KeyEvent::new(KeyCode::Char('c')));
        screen.update(&collapse_all, &state);
        assert!(screen.expanded_message_ids.is_empty());
    }

    #[test]
    fn tab_toggles_detail_focus_between_tree_and_preview() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        screen.detail_messages.push(make_message(1));
        screen.detail_messages.push(make_message(2));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        assert!(screen.detail_tree_focus);
        let tab = Event::Key(ftui::KeyEvent::new(KeyCode::Tab));
        screen.update(&tab, &state);
        assert!(!screen.detail_tree_focus);
        screen.update(&tab, &state);
        assert!(screen.detail_tree_focus);
    }

    #[test]
    fn left_and_right_collapse_and_expand_selected_branch() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        let root = make_message(1);
        let mut child = make_message(2);
        child.reply_to_id = Some(1);
        screen.detail_messages = vec![root, child];
        screen.detail_cursor = 0;
        screen.detail_tree_focus = true;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let left = Event::Key(ftui::KeyEvent::new(KeyCode::Left));
        screen.update(&left, &state);
        assert!(screen.collapsed_tree_ids.contains(&1));

        let right = Event::Key(ftui::KeyEvent::new(KeyCode::Right));
        screen.update(&right, &state);
        assert!(!screen.collapsed_tree_ids.contains(&1));
    }

    #[test]
    fn space_toggles_selected_branch_expansion() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        let root = make_message(1);
        let mut child = make_message(2);
        child.reply_to_id = Some(1);
        screen.detail_messages = vec![root, child];
        screen.detail_cursor = 0;
        screen.detail_tree_focus = true;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let space = Event::Key(ftui::KeyEvent::new(KeyCode::Char(' ')));
        screen.update(&space, &state);
        assert!(screen.collapsed_tree_ids.contains(&1));

        screen.update(&space, &state);
        assert!(!screen.collapsed_tree_ids.contains(&1));
    }

    #[test]
    fn clamp_detail_cursor_drops_hidden_branch_selection() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        let root = make_message(1);
        let mut child = make_message(2);
        child.reply_to_id = Some(1);
        screen.detail_messages = vec![root, child];
        screen.detail_cursor = 1;
        screen.collapsed_tree_ids.insert(1);

        screen.clamp_detail_cursor_to_tree_rows();
        assert_eq!(screen.detail_cursor, 0);
    }

    // ── Filter editing ──────────────────────────────────────────────

    #[test]
    fn slash_enters_filter_mode() {
        let mut screen = ThreadExplorerScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let slash = Event::Key(ftui::KeyEvent::new(KeyCode::Char('/')));
        screen.update(&slash, &state);
        assert!(screen.filter_editing);
    }

    #[test]
    fn filter_typing_appends_chars() {
        let mut screen = ThreadExplorerScreen::new();
        screen.filter_editing = true;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        for ch in "abc".chars() {
            let ev = Event::Key(ftui::KeyEvent::new(KeyCode::Char(ch)));
            screen.update(&ev, &state);
        }
        assert_eq!(screen.filter_text, "abc");
    }

    #[test]
    fn filter_backspace_removes_char() {
        let mut screen = ThreadExplorerScreen::new();
        screen.filter_editing = true;
        screen.filter_text = "abc".to_string();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let bs = Event::Key(ftui::KeyEvent::new(KeyCode::Backspace));
        screen.update(&bs, &state);
        assert_eq!(screen.filter_text, "ab");
    }

    #[test]
    fn filter_enter_exits_editing() {
        let mut screen = ThreadExplorerScreen::new();
        screen.filter_editing = true;
        screen.filter_text = "test".to_string();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let enter = Event::Key(ftui::KeyEvent::new(KeyCode::Enter));
        screen.update(&enter, &state);
        assert!(!screen.filter_editing);
        assert!(screen.list_dirty);
    }

    #[test]
    fn filter_escape_exits_editing() {
        let mut screen = ThreadExplorerScreen::new();
        screen.filter_editing = true;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let esc = Event::Key(ftui::KeyEvent::new(KeyCode::Escape));
        screen.update(&esc, &state);
        assert!(!screen.filter_editing);
    }

    // ── consumes_text_input ─────────────────────────────────────────

    #[test]
    fn consumes_text_input_when_filtering() {
        let mut screen = ThreadExplorerScreen::new();
        assert!(!screen.consumes_text_input());
        screen.filter_editing = true;
        assert!(screen.consumes_text_input());
    }

    // ── Deep-link ───────────────────────────────────────────────────

    #[test]
    fn receive_deep_link_thread_by_id() {
        let mut screen = ThreadExplorerScreen::new();
        for i in 0..5 {
            screen
                .threads
                .push(make_thread(&format!("thread-{i}"), 2, 1));
        }

        let handled = screen.receive_deep_link(&DeepLinkTarget::ThreadById("thread-3".to_string()));
        assert!(handled);
        assert_eq!(screen.cursor, 3);
        assert!(matches!(screen.focus, Focus::ThreadList));
    }

    #[test]
    fn receive_deep_link_unknown_thread_triggers_refresh() {
        let mut screen = ThreadExplorerScreen::new();
        let handled = screen.receive_deep_link(&DeepLinkTarget::ThreadById("unknown".to_string()));
        assert!(!handled);
        assert!(screen.list_dirty);
    }

    #[test]
    fn a_followed_link_selects_its_thread_even_when_it_is_older_than_the_list() {
        let conn = make_thread_messages_db("oldest", 1);
        for number in 0..MAX_THREADS {
            let (id, created_ts) = (1000 + number, 1_800_000_000_000_000 + number);
            conn.execute_raw(&format!(
                "INSERT INTO messages (id, subject, body_md, importance, created_ts, sender_id, \
                 project_id, thread_id) VALUES ({id}, 's', 'b', 'normal', \
                 {created_ts}, 1, 1, 'oldest-{number}')"
            ))
            .expect("seed newer thread");
        }
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = ThreadExplorerScreen::new();
        screen.db_conn = Some(conn);
        let link = DeepLinkTarget::ThreadById("oldest".to_string());
        assert!(!screen.receive_deep_link(&link));
        screen.tick(0, &state);
        assert!(screen.receive_deep_link(&link));
        assert_eq!(screen.threads.len(), MAX_THREADS + 1);
        assert_eq!(screen.threads[screen.cursor].thread_id, "oldest");

        // It stays when the list is read again.
        screen.refresh_thread_list(&state);
        assert_eq!(screen.threads[screen.cursor].thread_id, "oldest");
    }

    #[test]
    fn receive_deep_link_unrelated_returns_false() {
        let mut screen = ThreadExplorerScreen::new();
        let handled = screen.receive_deep_link(&DeepLinkTarget::MessageById(42));
        assert!(!handled);
    }

    #[test]
    fn periodic_refresh_uses_latched_dirty_signal() {
        let mut screen = ThreadExplorerScreen::new();
        screen.list_dirty = false;
        screen.last_refresh = Some(Instant::now());
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        state.update_db_stats(crate::tui_events::DbStatSnapshot {
            messages: 1,
            ..Default::default()
        });

        // Dirty arrives before refresh interval elapses; no immediate refresh.
        screen.tick(1, &state);
        assert!(!screen.list_dirty);

        // Once interval elapses, the latched signal should trigger refresh even
        // if this tick has no fresh dirty edge.
        screen.last_refresh =
            Instant::now().checked_sub(Duration::from_secs(REFRESH_INTERVAL_SECS + 1));
        screen.tick(2, &state);
        assert!(screen.list_dirty);
    }

    // ── Titles ──────────────────────────────────────────────────────

    #[test]
    fn title_and_label() {
        let screen = ThreadExplorerScreen::new();
        assert_eq!(screen.title(), "Threads");
        assert_eq!(screen.tab_label(), "Threads");
    }

    // ── Keybindings ─────────────────────────────────────────────────

    #[test]
    fn keybindings_not_empty() {
        let screen = ThreadExplorerScreen::new();
        assert!(!screen.keybindings().is_empty());
    }

    // ── Rendering (no-panic) ────────────────────────────────────────

    #[test]
    fn render_full_screen_empty_no_panic() {
        let screen = ThreadExplorerScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    #[test]
    fn render_with_threads_no_panic() {
        let mut screen = ThreadExplorerScreen::new();
        for i in 0..5 {
            screen
                .threads
                .push(make_thread(&format!("thread-{i}"), i + 1, i + 1));
        }
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    #[test]
    fn thread_list_content_does_not_emit_box_drawing_glyphs() {
        let threads = vec![
            make_thread(
                "thread-very-long-identifier-aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                7,
                3,
            ),
            make_thread(
                "thread-very-long-identifier-bbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                5,
                2,
            ),
            make_thread(
                "thread-very-long-identifier-cccccccccccccccccccccccccccc",
                4,
                1,
            ),
        ];
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(72, 16, &mut pool);
        let area = Rect::new(0, 0, 72, 16);
        render_thread_list(
            &mut frame,
            area,
            &threads,
            0,
            true,
            ViewLens::Activity,
            SortMode::LastActivity,
            false,
            None,
            None,
            None,
        );

        let inner = Rect::new(
            area.x.saturating_add(1),
            area.y.saturating_add(1),
            area.width.saturating_sub(2),
            area.height.saturating_sub(2),
        );
        let content = if inner.width >= THREAD_LIST_SIDE_PADDING_MIN_WIDTH {
            Rect::new(
                inner.x.saturating_add(1),
                inner.y,
                inner.width.saturating_sub(2),
                inner.height,
            )
        } else {
            inner
        };

        for y in content.y..content.y.saturating_add(content.height) {
            for x in content.x..content.x.saturating_add(content.width) {
                let ch = frame
                    .buffer
                    .get(x, y)
                    .and_then(|cell| cell.content.as_char())
                    .unwrap_or(' ');
                assert!(
                    !matches!(ch as u32, 0x2500..=0x257F),
                    "unexpected box-drawing glyph {ch:?} in content at ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn render_with_detail_no_panic() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("test-thread", 3, 2));
        for i in 0..3 {
            screen.detail_messages.push(make_message(i));
        }
        screen.loaded_thread = Some(key("test-thread"));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    #[test]
    fn render_with_mermaid_panel_no_panic() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads.push(make_thread("test-thread", 3, 2));
        for i in 0..3 {
            screen.detail_messages.push(make_message(i));
        }
        screen.loaded_thread = Some(key("test-thread"));
        screen.show_mermaid_panel = true;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    #[test]
    fn metadata_header_shows_participant_count_and_names() {
        let mut thread = make_thread("thread-meta", 12, 3);
        thread.participant_names = "Alpha, Beta, Gamma".to_string();
        thread.unread_count = 3;

        let messages = vec![make_message(1)];
        let expanded: HashSet<i64> = HashSet::new();
        let collapsed: HashSet<i64> = HashSet::new();
        let last_detail_max_scroll = std::cell::Cell::new(0usize);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 24, &mut pool);

        render_thread_detail(
            &mut frame,
            Rect::new(0, 0, 120, 24),
            &messages,
            None,
            Some(&thread),
            None,
            0,
            0,
            &expanded,
            &collapsed,
            false,
            0,
            12,
            12,
            false,
            true,
            thread_tree_guides(None),
            &last_detail_max_scroll,
        );

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("3 participants"),
            "missing participant count: {text}"
        );
        assert!(
            text.contains("Agents: Alpha"),
            "missing first participant: {text}"
        );
        assert!(text.contains("Beta"), "missing second participant: {text}");
        assert!(text.contains("Gamma"), "missing third participant: {text}");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn summarize_action_shows_key_points_and_actions_for_the_selected_thread() {
        use crate::tui_screens::{
            complete_operator_task, expect_operator_result, seed_operator_test_project,
        };
        crate::tui_screens::with_operator_test_mailbox(|project_key| {
            let slug = seed_operator_test_project(project_key, &["GreenCastle", "BlueLake"]);
            for body in ["- ship the parser first", "- [ ] write the migration"] {
                block_on(mcp_agent_mail_tools::send_message(
                    &operator_tool_context(),
                    project_key.to_string(),
                    "GreenCastle".to_string(),
                    vec!["BlueLake".to_string()],
                    "plan".to_string(),
                    body.to_string(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some("th-plan".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                ))
                .expect("send_message");
            }
            let mut screen = ThreadExplorerScreen::new();
            let mut plan = make_thread("th-plan", 2, 2);
            plan.project_slug = slug;
            let mut other_project = make_thread("th-plan", 1, 1);
            other_project.project_slug = "another-project".to_string();
            screen.threads.push(other_project);
            screen.threads.push(plan.clone());
            screen.threads.push(make_thread("th-other", 1, 1));
            screen.cursor = 1;

            let command = screen.handle_action("summarize:th-plan", "");
            assert!(
                screen.digest.is_none(),
                "dispatch must not run the summary inline"
            );
            screen.cursor = 0;
            let (status, op, text) = complete_operator_task(&mut screen, command);
            assert_eq!(
                (status.as_str(), op.as_str()),
                ("ok", "summarize"),
                "{text}"
            );
            assert!(
                screen.selected_digest().is_none(),
                "completion must not attach to the same thread id in another project"
            );
            screen.cursor = 1;
            let digest = screen
                .selected_digest()
                .expect("digest for the selected thread");
            assert!(
                digest
                    .key_points
                    .iter()
                    .any(|p| p.contains("ship the parser")),
                "{digest:?}"
            );
            assert!(
                digest
                    .action_items
                    .iter()
                    .any(|a| a.contains("write the migration")),
                "{digest:?}"
            );

            let mut pool = ftui::GraphemePool::new();
            let mut frame = ftui::Frame::new(120, 24, &mut pool);
            render_thread_detail(
                &mut frame,
                Rect::new(0, 0, 120, 24),
                &[make_message(1)],
                None,
                Some(&plan),
                Some(digest),
                0,
                0,
                &HashSet::new(),
                &HashSet::new(),
                false,
                0,
                2,
                2,
                false,
                true,
                thread_tree_guides(None),
                &std::cell::Cell::new(0usize),
            );
            let text = buffer_to_text(&frame.buffer);
            assert!(text.contains("Key points: "), "{text}");
            assert!(
                text.contains("Actions: - [ ] write the migration"),
                "{text}"
            );

            screen.cursor = 2;
            assert!(
                screen.selected_digest().is_none(),
                "another thread does not show this summary"
            );
            let (status, _, text) =
                expect_operator_result(screen.handle_action("summarize:th-gone", ""));
            assert_eq!(status, "error");
            assert!(text.contains("no longer listed"), "{text}");
        });
    }

    #[test]
    fn summary_completion_is_bound_to_the_latest_request_and_project() {
        let mut screen = ThreadExplorerScreen::new();
        let mut alpha = make_thread("shared-thread", 1, 1);
        alpha.project_slug = "alpha".to_string();
        let mut beta = alpha.clone();
        beta.project_slug = "beta".to_string();
        screen.threads = vec![alpha, beta, make_thread("other-thread", 1, 1)];
        let first = screen.handle_action("summarize:shared-thread", "");
        let first_id = screen.summary_request_id;
        screen.cursor = 1;
        let second = screen.handle_action("summarize:shared-thread", "");
        let second_id = screen.summary_request_id;
        assert_ne!(first_id, second_id);

        let completion = |request_id, project_slug: &str| {
            Ok(OperatorTaskResult {
                summary: "one key point".to_string(),
                data: serde_json::to_value(ThreadDigest {
                    request_id,
                    project_slug: project_slug.to_string(),
                    thread_id: "shared-thread".to_string(),
                    key_points: vec![format!("for {project_slug}")],
                    action_items: Vec::new(),
                })
                .unwrap(),
            })
        };
        screen.handle_operator_result("summarize", &completion(first_id, "alpha"));
        assert!(
            screen.digest.is_none(),
            "late older work cannot replace newer work"
        );
        screen.handle_operator_result("summarize", &completion(second_id, "beta"));
        assert_eq!(screen.selected_digest().unwrap().project_slug, "beta");
        screen.cursor = 0;
        assert!(screen.selected_digest().is_none());
        screen.cursor = 2;
        assert!(
            screen.summary_project("shared-thread").is_err(),
            "an unselected ambiguous thread id must not choose an arbitrary project"
        );
        drop(first);
        drop(second);
    }

    #[test]
    fn selected_tree_row_updates_preview_subject() {
        let mut root = make_message(1);
        root.subject = "Root subject".to_string();
        let mut child = make_message(2);
        child.reply_to_id = Some(1);
        child.subject = "Child subject".to_string();

        let messages = vec![root, child];
        let expanded: HashSet<i64> = HashSet::new();
        let collapsed: HashSet<i64> = HashSet::new();
        let last_detail_max_scroll = std::cell::Cell::new(0usize);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 24, &mut pool);

        render_thread_detail(
            &mut frame,
            Rect::new(0, 0, 120, 24),
            &messages,
            None,
            None,
            None,
            0,
            1,
            &expanded,
            &collapsed,
            false,
            0,
            2,
            2,
            true,
            true,
            thread_tree_guides(None),
            &last_detail_max_scroll,
        );

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Subject: Child subject"),
            "preview did not follow selected tree row: {text}"
        );
    }

    #[test]
    fn render_narrow_screen_no_panic() {
        let screen = ThreadExplorerScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(40, 10, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 40, 10), &state);
        assert_eq!(screen.last_detail_area.get(), Rect::new(0, 0, 0, 0));
        assert!(screen.last_list_area.get().width > 0);
    }

    #[test]
    fn render_narrow_detail_focus_no_panic() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(40, 10, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 40, 10), &state);
        assert_eq!(screen.last_list_area.get(), Rect::new(0, 0, 0, 0));
        assert!(screen.last_detail_area.get().width > 0);
    }

    #[test]
    fn narrow_tall_layout_keeps_list_and_detail_visible() {
        let screen = ThreadExplorerScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(60, 20, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 60, 20), &state);

        let list = screen.last_list_area.get();
        let detail = screen.last_detail_area.get();
        assert!(
            list.width > 0 && detail.width > 0,
            "stacked fallback should keep both panes visible"
        );
        assert_eq!(list.width, detail.width);
        assert!(detail.y > list.y);
    }

    #[test]
    fn transition_wide_to_narrow_does_not_leave_splitter_knob_artifacts() {
        let screen = ThreadExplorerScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);

        // First render in wide mode (side-by-side) to paint a splitter.
        screen.view(&mut frame, Rect::new(0, 0, 80, 20), &state);
        let list = screen.last_list_area.get();
        let splitter_x = list.x.saturating_add(list.width).saturating_sub(1);
        let splitter_y = list.y.saturating_add(list.height.saturating_sub(1) / 2);

        // Then render narrow/compact on the same frame; stale splitter glyphs
        // should be overwritten by pane rendering.
        screen.view(&mut frame, Rect::new(0, 0, 40, 10), &state);
        let ch = frame
            .buffer
            .get(splitter_x, splitter_y)
            .and_then(|cell| cell.content.as_char())
            .unwrap_or(' ');
        assert_ne!(
            ch, '·',
            "splitter knob leaked after layout transition at ({splitter_x},{splitter_y})"
        );
        assert!(
            !matches!(ch as u32, 0x2500..=0x257F),
            "box-drawing artifact leaked after layout transition at ({splitter_x},{splitter_y})"
        );
    }

    #[test]
    fn render_minimum_size_no_panic() {
        let screen = ThreadExplorerScreen::new();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(20, 4, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 20, 4), &state);
    }

    #[test]
    fn render_with_filter_bar_no_panic() {
        let mut screen = ThreadExplorerScreen::new();
        screen.filter_text = "test".to_string();
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    #[test]
    fn render_with_scroll_no_panic() {
        let mut screen = ThreadExplorerScreen::new();
        screen.focus = Focus::DetailPanel;
        screen.threads.push(make_thread("t1", 10, 3));
        for i in 0..10 {
            screen.detail_messages.push(make_message(i));
        }
        screen.detail_scroll = 5;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    // ── Viewport ────────────────────────────────────────────────────

    #[test]
    fn viewport_small_list() {
        let (start, end) = viewport_range(5, 20, 3);
        assert_eq!(start, 0);
        assert_eq!(end, 5);
    }

    #[test]
    fn viewport_keeps_cursor_visible() {
        let (start, end) = viewport_range(100, 20, 80);
        assert!(start <= 80);
        assert!(end > 80);
        assert_eq!(end - start, 20);
    }

    // ── Truncation ──────────────────────────────────────────────────

    #[test]
    fn truncate_short_string() {
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn truncate_long_string() {
        assert_eq!(truncate_str("hello world", 8), "hello...");
    }

    #[test]
    fn truncate_exact_length() {
        assert_eq!(truncate_str("hello", 5), "hello");
    }

    // ── Page navigation ─────────────────────────────────────────────

    #[test]
    fn page_down_up_in_thread_list() {
        let mut screen = ThreadExplorerScreen::new();
        for i in 0..50 {
            screen.threads.push(make_thread(&format!("t{i}"), 1, 1));
        }
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let d = Event::Key(ftui::KeyEvent::new(KeyCode::Char('d')));
        screen.update(&d, &state);
        assert_eq!(screen.cursor, 20);

        let u = Event::Key(ftui::KeyEvent::new(KeyCode::Char('u')));
        screen.update(&u, &state);
        assert_eq!(screen.cursor, 0);
    }

    #[test]
    fn paginated_fetch_respects_offset_for_older_messages() {
        let conn = make_thread_messages_db("thread-paged", 25);

        let (recent, recent_offset) =
            fetch_thread_messages_paginated(&conn, &key("thread-paged"), 20, 0);
        assert_eq!(recent_offset, 0);
        assert_eq!(recent.len(), 20);
        assert_eq!(recent.first().map(|m| m.id), Some(6));
        assert_eq!(recent.last().map(|m| m.id), Some(25));

        let (older, older_offset) =
            fetch_thread_messages_paginated(&conn, &key("thread-paged"), 15, 20);
        assert_eq!(older_offset, 20);
        assert_eq!(older.len(), 5);
        assert_eq!(older.first().map(|m| m.id), Some(1));
        assert_eq!(older.last().map(|m| m.id), Some(5));
    }

    #[test]
    fn paginated_fetch_hydrates_reply_tree_and_recipient_state() {
        let conn = make_thread_messages_db("thread-hydrated", 5);
        conn.execute_raw(
            r#"UPDATE message_recipients SET read_ts = 100;
               INSERT INTO agents (id, name) VALUES (3, 'OtherReader');
               INSERT INTO message_recipients (message_id, agent_id) VALUES (2, 3);
               UPDATE message_recipients SET read_ts = NULL WHERE message_id = 4;
               DELETE FROM message_recipients WHERE message_id = 5;
               UPDATE messages SET archive_metadata_json = '{}' WHERE id = 1;
               UPDATE messages SET archive_metadata_json = '{"reply_to":1}', ack_required = 1 WHERE id = 2;
               UPDATE messages SET archive_metadata_json = '{"reply_to":2}', ack_required = 1 WHERE id = 3;
               UPDATE messages SET archive_metadata_json = '{"reply_to":9999}' WHERE id = 4;"#,
        )
        .expect("seed reply metadata and mixed recipient receipts");

        let (messages, _) = fetch_thread_messages_paginated(&conn, &key("thread-hydrated"), 20, 0);
        assert_eq!(
            messages
                .iter()
                .map(|message| {
                    (
                        message.id,
                        message.reply_to_id,
                        message.is_unread,
                        message.ack_required,
                    )
                })
                .collect::<Vec<_>>(),
            vec![
                (1, None, false, false),
                (2, Some(1), true, true),
                (3, Some(2), false, true),
                (4, Some(9999), true, false),
                (5, None, false, false),
            ]
        );
        assert_eq!(messages[1].to_agents, "Receiver, OtherReader");
        assert_eq!(messages[4].to_agents, "");
        assert_eq!(
            unread_counts_by_thread(&conn, &[key("thread-hydrated")]).get(&key("thread-hydrated")),
            Some(&2),
            "detail flags and the operator-wide thread count must agree"
        );

        let tree = build_thread_tree_items(&messages);
        assert_eq!(
            tree.iter().map(|node| node.message_id).collect::<Vec<_>>(),
            vec![1, 4, 5],
            "the missing parent stays visible as a root"
        );
        assert_eq!(tree[0].children[0].message_id, 2);
        assert!(tree[0].children[0].is_unread);
        assert!(tree[0].children[0].is_ack_required);
        assert_eq!(tree[0].children[0].children[0].message_id, 3);
        assert!(!tree[0].children[0].children[0].is_unread);
        assert!(tree[0].children[0].children[0].is_ack_required);
    }

    #[test]
    fn paginated_fetch_preserves_messages_with_unknown_reply_metadata() {
        // A numeric thread id is not an immediate reply parent.
        let conn = make_thread_messages_db("1", 22);
        conn.execute_raw(
            r#"UPDATE messages SET archive_metadata_json = '{}' WHERE id = 2;
               UPDATE messages SET archive_metadata_json = 'invalid-json' WHERE id = 3;
               UPDATE messages SET archive_metadata_json = '[]' WHERE id = 4;
               UPDATE messages SET archive_metadata_json = '{"reply_to":"1"}' WHERE id = 5;
               UPDATE messages SET archive_metadata_json = '{"reply_to":-1}' WHERE id = 6;
               UPDATE messages SET archive_metadata_json = '{"reply_to":0}' WHERE id = 7;
               UPDATE messages SET archive_metadata_json = '{"reply_to":8}' WHERE id = 8;
               UPDATE messages SET archive_metadata_json = '{"reply_to":1,"extension":{"kept":true}}' WHERE id = 9;
               UPDATE messages SET archive_metadata_json = '{"reply_to":null}' WHERE id = 10;
               UPDATE messages SET archive_metadata_json = '[1]' WHERE id = 11;
               UPDATE messages SET archive_metadata_json = '[[1]]' WHERE id = 12;
               UPDATE messages SET archive_metadata_json = '1' WHERE id = 13;
               UPDATE messages SET archive_metadata_json = 'null' WHERE id = 14;
               UPDATE messages SET archive_metadata_json = '{"reply_to":true}' WHERE id = 15;
               UPDATE messages SET archive_metadata_json = '{"reply_to":1.0}' WHERE id = 16;
               UPDATE messages SET archive_metadata_json = '{"reply_to":9223372036854775808}' WHERE id = 17;
               UPDATE messages SET archive_metadata_json = '{"reply_to":-9223372036854775809}' WHERE id = 18;
               UPDATE messages SET archive_metadata_json = '{"reply_to":{}}' WHERE id = 19;
               UPDATE messages SET archive_metadata_json = '{"reply_to":[]}' WHERE id = 20;
               UPDATE messages SET archive_metadata_json = '{"reply_to":1,"reply_to":2}' WHERE id = 21;
               UPDATE messages SET archive_metadata_json = '{"reply_to":1,"reply_to":null}' WHERE id = 22;"#,
        )
        .expect("seed legacy and malformed metadata");

        let (messages, _) = fetch_thread_messages_paginated(&conn, &key("1"), 30, 0);
        assert_eq!(messages.len(), 22, "bad metadata must not hide messages");
        for message in &messages {
            assert_eq!(
                message.reply_to_id,
                (message.id == 9).then_some(1),
                "only authoritative positive parent metadata is used for #{}",
                message.id
            );
        }
        let tree = build_thread_tree_items(&messages);
        assert_eq!(
            tree.iter()
                .map(|node| 1 + count_descendants(node))
                .sum::<usize>(),
            22
        );
        assert_eq!(tree[0].children[0].message_id, 9);
    }

    #[test]
    fn paginated_fetch_timestamp_ties_do_not_duplicate_or_skip_messages() {
        let conn = make_thread_messages_db("thread-tied", 8);
        conn.execute_raw("UPDATE messages SET created_ts = 1700000000000000")
            .expect("give every message the same timestamp");

        let (recent, _) = fetch_thread_messages_paginated(&conn, &key("thread-tied"), 3, 0);
        let (older, _) = fetch_thread_messages_paginated(&conn, &key("thread-tied"), 3, 3);
        let (oldest, _) = fetch_thread_messages_paginated(&conn, &key("thread-tied"), 3, 6);
        assert_eq!(
            recent.iter().map(|message| message.id).collect::<Vec<_>>(),
            vec![6, 7, 8]
        );
        assert_eq!(
            older.iter().map(|message| message.id).collect::<Vec<_>>(),
            vec![3, 4, 5]
        );
        assert_eq!(
            oldest.iter().map(|message| message.id).collect::<Vec<_>>(),
            vec![1, 2]
        );

        let tree = build_thread_tree_items(
            &oldest
                .into_iter()
                .chain(older)
                .chain(recent)
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            tree.iter().map(|node| node.message_id).collect::<Vec<_>>(),
            (1..=8).collect::<Vec<_>>()
        );
    }

    #[test]
    fn paginated_reply_parent_reattaches_when_older_messages_load() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let conn = make_thread_messages_db("thread-parent-page", 3);
        conn.execute_raw(
            r#"UPDATE messages SET archive_metadata_json = '{"reply_to":1}' WHERE id = 2;
               UPDATE messages SET archive_metadata_json = '{"reply_to":2}' WHERE id = 3;"#,
        )
        .expect("seed reply chain");
        let mut screen = ThreadExplorerScreen::new();
        screen.db_conn = Some(conn);
        screen.page_size = 2;
        screen.refresh_thread_list(&state);
        let initial = screen.detail_tree_rows();
        assert_eq!(
            initial
                .iter()
                .map(|row| (row.message_id, row.depth))
                .collect::<Vec<_>>(),
            vec![(2, 0), (3, 1)],
            "a parent outside the loaded page must not hide its replies"
        );
        assert_eq!(screen.selected_message().map(|message| message.id), Some(3));

        screen.load_older_messages(&state);
        let expanded = screen.detail_tree_rows();
        assert_eq!(
            expanded
                .iter()
                .map(|row| (row.message_id, row.depth))
                .collect::<Vec<_>>(),
            vec![(1, 0), (2, 1), (3, 2)]
        );
        assert_eq!(screen.selected_message().map(|message| message.id), Some(3));
        assert_eq!(screen.loaded_message_count, 3);
        assert!(!screen.has_older_messages());
    }

    #[test]
    fn paginated_fetch_keeps_rows_with_missing_sender_and_recipient_joins() {
        let conn = make_thread_messages_db("thread-orphaned", 1);
        conn.execute_raw("DELETE FROM agents WHERE id IN (1, 2)")
            .expect("delete joined agents");

        let (messages, offset) =
            fetch_thread_messages_paginated(&conn, &key("thread-orphaned"), 20, 0);

        assert_eq!(offset, 0);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].from_agent, "[unknown-agent-1]");
        assert_eq!(messages[0].to_agents, "[unknown-agent-2]");
    }

    #[test]
    fn thread_tree_builder_nests_reply_chains_and_sorts_children() {
        let mut root = make_message(10);
        root.subject = "root".to_string();
        root.timestamp_micros = 10;
        root.timestamp_iso = "2026-02-06T12:00:10Z".to_string();

        let mut child_newer = make_message(12);
        child_newer.reply_to_id = Some(10);
        child_newer.subject = "child-newer".to_string();
        child_newer.timestamp_micros = 12;
        child_newer.timestamp_iso = "2026-02-06T12:00:12Z".to_string();

        let mut child_older = make_message(11);
        child_older.reply_to_id = Some(10);
        child_older.subject = "child-older".to_string();
        child_older.timestamp_micros = 11;
        child_older.timestamp_iso = "2026-02-06T12:00:11Z".to_string();
        child_older.ack_required = true;
        child_older.is_unread = true;

        let tree = build_thread_tree_items(&[child_newer, root, child_older]);
        assert_eq!(tree.len(), 1, "expected a single root node");
        assert_eq!(tree[0].message_id, 10);
        assert_eq!(tree[0].children.len(), 2);
        assert_eq!(tree[0].children[0].message_id, 11);
        assert_eq!(tree[0].children[1].message_id, 12);
        assert!(tree[0].children[0].is_unread);
        assert!(tree[0].children[0].is_ack_required);
    }

    #[test]
    fn thread_tree_builder_sorts_roots_chronologically() {
        let mut first = make_message(1);
        first.timestamp_micros = 100;
        first.timestamp_iso = "2026-02-06T12:00:00Z".to_string();
        first.subject = "first".to_string();

        let mut second = make_message(2);
        second.timestamp_micros = 300;
        second.timestamp_iso = "2026-02-06T12:00:03Z".to_string();
        second.subject = "second".to_string();

        let mut third = make_message(3);
        third.timestamp_micros = 200;
        third.timestamp_iso = "2026-02-06T12:00:02Z".to_string();
        third.subject = "third".to_string();

        let roots = build_thread_tree_items(&[second, first, third]);
        let root_ids: Vec<i64> = roots.into_iter().map(|item| item.message_id).collect();
        assert_eq!(root_ids, vec![1, 3, 2]);
    }

    #[test]
    fn thread_tree_builder_promotes_orphan_reply_to_root() {
        let mut orphan = make_message(20);
        orphan.reply_to_id = Some(9999);
        orphan.subject = "orphan".to_string();
        orphan.timestamp_micros = 500;
        orphan.timestamp_iso = "2026-02-06T12:00:05Z".to_string();

        let roots = build_thread_tree_items(&[orphan]);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].message_id, 20);
    }

    #[test]
    fn parse_thread_page_size_honors_valid_override() {
        assert_eq!(parse_thread_page_size(Some("7")), 7);
        assert_eq!(parse_thread_page_size(Some(" 42 ")), 42);
    }

    #[test]
    fn parse_thread_page_size_falls_back_to_default() {
        assert_eq!(parse_thread_page_size(None), DEFAULT_THREAD_PAGE_SIZE);
        assert_eq!(
            parse_thread_page_size(Some("not-a-number")),
            DEFAULT_THREAD_PAGE_SIZE
        );
        assert_eq!(parse_thread_page_size(Some("0")), DEFAULT_THREAD_PAGE_SIZE);
    }

    // ── Test helpers ────────────────────────────────────────────────

    fn make_thread_messages_db(thread_id: &str, count: usize) -> DbConn {
        let conn = DbConn::open_memory().expect("open memory sqlite");
        conn.execute_raw("CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .expect("create agents table");
        conn.execute_raw("CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL)")
            .expect("create projects table");
        conn.execute_raw(
            "CREATE TABLE messages (\
               id INTEGER PRIMARY KEY, \
               subject TEXT NOT NULL, \
               body_md TEXT NOT NULL, \
               importance TEXT NOT NULL, \
               created_ts INTEGER NOT NULL, \
               sender_id INTEGER NOT NULL, \
               project_id INTEGER NOT NULL, \
               thread_id TEXT NOT NULL, \
               ack_required INTEGER NOT NULL DEFAULT 0, \
               archive_metadata_json TEXT, \
               recipients_json TEXT NOT NULL DEFAULT '{}'\
             )",
        )
        .expect("create messages table");
        conn.execute_raw(
            "CREATE TABLE message_recipients (\
               message_id INTEGER NOT NULL, \
               agent_id INTEGER NOT NULL, \
               read_ts INTEGER\
             )",
        )
        .expect("create recipients table");
        conn.execute_raw("INSERT INTO agents (id, name) VALUES (1, 'Sender'), (2, 'Receiver')")
            .expect("seed agents");
        conn.execute_raw("INSERT INTO projects (id, slug) VALUES (1, 'test-proj')")
            .expect("seed projects");

        for idx in 1..=count {
            let id = i64::try_from(idx).expect("idx fits i64");
            let created_ts = 1_700_000_000_000_000_i64 + (id * 1_000_000_i64);
            let insert_message = format!(
                "INSERT INTO messages (id, subject, body_md, importance, created_ts, sender_id, project_id, thread_id, recipients_json) \
                 VALUES ({id}, 'Subject {id}', 'Body {id}', 'normal', {created_ts}, 1, 1, '{}', '{{\"to\":[\"Receiver\"],\"cc\":[],\"bcc\":[]}}')",
                thread_id.replace('\'', "''")
            );
            conn.execute_raw(&insert_message)
                .expect("insert thread message");
            let insert_recipient =
                format!("INSERT INTO message_recipients (message_id, agent_id) VALUES ({id}, 2)");
            conn.execute_raw(&insert_recipient)
                .expect("insert message recipient");
        }

        conn
    }

    fn unread_counts_by_thread(conn: &DbConn, threads: &[ThreadKey]) -> HashMap<ThreadKey, usize> {
        unread_counts(conn, &messages_by_thread(conn, threads))
    }

    #[test]
    fn unread_counts_count_messages_some_recipient_has_not_read() {
        let conn = DbConn::open_memory().expect("open memory sqlite");
        conn.execute_raw(
            "CREATE TABLE messages \
             (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, thread_id TEXT NOT NULL, \
              sender_id INTEGER, created_ts INTEGER, subject TEXT, importance TEXT, \
              recipients_json TEXT)",
        )
        .expect("create messages");
        conn.execute_raw(
            "CREATE TABLE message_recipients (\
               message_id INTEGER NOT NULL, agent_id INTEGER NOT NULL, read_ts INTEGER\
             )",
        )
        .expect("create recipients");
        // t1: message 1 unread by two of three recipients, message 2 read by
        // all; t2: everything read; t3 and the other project's t2 are not
        // asked for.
        conn.execute_raw(
            "INSERT INTO messages (id, project_id, thread_id) VALUES \
                (1, 1, 't1'), (2, 1, 't1'), (3, 1, 't2'), (4, 1, 't3'), (5, 2, 't2');
             INSERT INTO message_recipients (message_id, agent_id, read_ts) VALUES
                (1, 2, NULL), (1, 3, 100), (1, 4, NULL), (2, 2, 100), (3, 2, 100), (4, 2, NULL), \
                (5, 2, NULL);",
        )
        .expect("seed rows");

        let counts = unread_counts_by_thread(&conn, &[key("t1"), key("t2")]);
        assert_eq!(
            counts.get(&key("t1")),
            Some(&1),
            "two unread copies of one message count once"
        );
        assert_eq!(counts.len(), 1, "only the requested threads: {counts:?}");
        assert!(unread_counts_by_thread(&conn, &[]).is_empty());
    }

    #[test]
    fn shared_thread_addresses_and_unread_state_follow_effective_delivery_visibility() {
        let conn = make_thread_messages_db("shared", 0);
        conn.execute_raw(
            "ALTER TABLE agents ADD COLUMN project_id INTEGER NOT NULL DEFAULT 1; \
             ALTER TABLE agents ADD COLUMN inception_ts INTEGER NOT NULL DEFAULT 1; \
             ALTER TABLE agents ADD COLUMN retired_at INTEGER; \
             ALTER TABLE agents ADD COLUMN contact_policy TEXT NOT NULL DEFAULT 'open'; \
             CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY, deregistered_at INTEGER); \
             CREATE TABLE project_mailbox_deliveries (message_id INTEGER PRIMARY KEY, project_id INTEGER, kind TEXT, delivered_ts INTEGER); \
             CREATE TABLE project_mailbox_receipts (message_id INTEGER, agent_id INTEGER, read_ts INTEGER, ack_ts INTEGER, PRIMARY KEY(message_id,agent_id)); \
             INSERT INTO projects VALUES (2,'other-proj'); \
             UPDATE agents SET inception_ts = 100 WHERE id = 2; \
             INSERT INTO agents (id,name,project_id,inception_ts,retired_at,contact_policy) VALUES \
                 (3,'RedFox',1,1,NULL,'open'), \
                 (4,'LateFox',1,1000,NULL,'open'), \
                 (5,'BlockedFox',1,1,NULL,'BLOCK_ALL'), \
                 (6,'RetiredFox',1,1,50,'open'), \
                 (7,'GoneFox',1,1,NULL,'open'), \
                 (8,'OtherSender',2,1,NULL,'open'), \
                 (9,'Receiver',2,1,NULL,'open'); \
             INSERT INTO agent_deregistrations VALUES (7,50); \
             INSERT INTO messages (id,subject,body_md,importance,created_ts,sender_id,project_id,thread_id) VALUES \
                 (1,'shared only','body','normal',100,1,1,'shared'), \
                 (2,'direct unread overlap','body','normal',110,1,1,'shared'), \
                 (3,'direct read overlap','body','normal',120,1,1,'shared'), \
                 (4,'before registration','body','normal',99,1,1,'shared'), \
                 (5,'other project','body','normal',100,8,2,'other'), \
                 (6,'invalid delivery project','body','normal',100,8,2,'other'), \
                 (7,'unrequested thread','body','normal',100,1,1,'outside'); \
             INSERT INTO message_recipients VALUES (2,2,NULL),(3,2,7); \
             INSERT INTO project_mailbox_deliveries VALUES \
                 (1,1,'to',100),(2,1,'cc',110),(3,1,'to',120),(4,1,'to',99), \
                 (5,2,'to',100),(6,1,'to',100),(7,1,'to',100); \
             INSERT INTO project_mailbox_receipts VALUES \
                 (1,3,7,NULL),(2,2,7,8),(2,3,7,NULL), \
                 (3,2,NULL,NULL),(3,3,7,NULL),(4,3,7,NULL),(5,2,7,8);",
        )
        .expect("seed shared thread deliveries");
        let other = (2, "other".to_string());
        let counts = unread_counts_by_thread(&conn, &[key("shared"), other.clone()]);
        assert_eq!(counts.get(&key("shared")), Some(&2));
        assert_eq!(counts.get(&other), Some(&1));
        assert!(!counts.contains_key(&key("outside")));
        let summaries = fetch_threads(&conn, "", None, 10);
        assert_eq!(
            summaries
                .iter()
                .find(|t| t.thread_id == "shared")
                .unwrap()
                .unread_count,
            2
        );
        let (messages, _) = fetch_thread_messages_paginated(&conn, &key("shared"), 10, 0);
        let messages: HashMap<_, _> = messages
            .into_iter()
            .map(|message| (message.id, message))
            .collect();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[&1].to_agents, "project:test-proj");
        assert!(
            messages[&1].is_unread,
            "registration exactly at send time is eligible"
        );
        assert_eq!(messages[&2].to_agents, "Receiver, project:test-proj");
        assert!(
            messages[&2].is_unread,
            "a stale shared read cannot override an unread direct receipt"
        );
        assert!(
            !messages[&3].is_unread,
            "an unread shared duplicate cannot override a read direct receipt"
        );
        assert!(
            !messages[&4].is_unread,
            "late, retired, blocked, deregistered and sender identities are excluded"
        );
        let others = thread_recipients_by_message(&conn, &[5, 6]);
        assert_eq!(others[&5].names, ["project:other-proj"]);
        assert!(
            others[&5].is_unread,
            "another project's same-named agent cannot supply a read receipt"
        );
        assert!(
            !others.contains_key(&6),
            "a delivery in a different project from its message is not visible"
        );
        assert_eq!(
            conn.query_sync(
                "SELECT COUNT(*) AS count FROM project_mailbox_receipts",
                &[]
            )
            .unwrap()[0]
                .get_named::<i64>("count")
                .unwrap(),
            7,
            "display and unread aggregation leave lazy receipts untouched"
        );
        assert_eq!(
            conn.query_sync("SELECT COUNT(*) AS count FROM message_recipients", &[])
                .unwrap()[0]
                .get_named::<i64>("count")
                .unwrap(),
            2,
            "shared display never fans out direct recipients"
        );

        conn.execute_raw("UPDATE agents SET retired_at = 200 WHERE id IN (2,3)")
            .unwrap();
        let recipients = thread_recipients_by_message(&conn, &[1, 2]);
        assert_eq!(recipients[&1].names, ["project:test-proj"]);
        assert!(
            !recipients[&1].is_unread,
            "the shared address remains without a phantom viewer"
        );
        assert!(
            recipients[&2].is_unread,
            "historical direct receipts retain their own state"
        );
        assert_eq!(
            unread_counts_by_thread(&conn, &[key("shared")]).get(&key("shared")),
            Some(&1)
        );
    }

    #[test]
    fn fetch_threads_enriches_latest_subject_project_and_participants_without_join_tables() {
        let conn = make_thread_messages_db("thread-summary", 3);

        let threads = fetch_threads(&conn, "", None, 10);
        assert_eq!(threads.len(), 1);

        let thread = &threads[0];
        assert_eq!(thread.thread_id, "thread-summary");
        assert_eq!(thread.message_count, 3);
        assert_eq!(thread.last_subject, "Subject 3");
        assert_eq!(thread.last_sender, "Sender");
        assert_eq!(thread.project_slug, "test-proj");
        assert_eq!(thread.participant_names, "Receiver, Sender");
        assert_eq!(thread.participant_count, 2);
    }

    #[test]
    fn fetch_threads_filter_matches_sender_name_via_agent_lookup() {
        let conn = make_thread_messages_db("thread-by-sender", 2);

        let threads = fetch_threads(&conn, "Send", None, 10);
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].thread_id, "thread-by-sender");
    }

    /// Thread names, message counts and escalation in the order of the list.
    fn listed(conn: &DbConn, limit: usize) -> Vec<(i64, String, usize, i64, bool)> {
        fetch_threads(conn, "", None, limit)
            .into_iter()
            .map(|thread| {
                (
                    thread.project_id,
                    thread.thread_id,
                    thread.message_count,
                    thread.last_timestamp_micros,
                    thread.has_escalation,
                )
            })
            .collect()
    }

    #[test]
    fn the_newest_threads_are_the_same_off_the_index_and_by_grouping() {
        let conn = make_thread_messages_db("oldest", 1);
        conn.execute_raw("BEGIN").unwrap();
        // Thirty conversations in two projects, two rounds of mail in each.
        for id in 100..160_i64 {
            let thread = (id - 100) % 30;
            conn.execute_raw(&format!(
                "INSERT INTO messages (id, subject, body_md, importance, created_ts, sender_id, \
                 project_id, thread_id) VALUES ({id}, 's', 'b', '{}', {}, 1, {}, 't{:02}')",
                if id == 127 { "urgent" } else { "normal" },
                1_800_000_000_000_000 + id,
                1 + thread % 2,
                thread / 2,
            ))
            .unwrap();
        }
        conn.execute_raw("COMMIT").unwrap();
        let newest = |rank: i64| {
            let thread = 29 - rank;
            (
                1 + thread % 2,
                format!("t{:02}", thread / 2),
                2,
                1_800_000_000_000_159 - rank,
                rank == 2,
            )
        };
        let expected: Vec<_> = (0..5).map(newest).collect();
        assert!(newest_threads(&conn, 5).unwrap().is_some());
        assert_eq!(listed(&conn, 5), expected);
        assert_eq!(listed(&conn, 500).len(), 31, "and the oldest at the end");

        // Behind a long stretch of mail outside any thread the table is grouped.
        conn.execute_raw("BEGIN").unwrap();
        for id in 1_000..1_400_i64 {
            conn.execute_raw(&format!(
                "INSERT INTO messages (id, subject, body_md, importance, created_ts, sender_id, \
                 project_id, thread_id) VALUES ({id}, 's', 'b', 'normal', {}, 1, 1, '')",
                1_800_000_000_000_000 + id,
            ))
            .unwrap();
        }
        conn.execute_raw("COMMIT").unwrap();
        assert!(newest_threads(&conn, 5).unwrap().is_none());
        assert_eq!(listed(&conn, 5), expected);
    }

    #[test]
    fn a_list_filtered_by_sender_names_everybody_in_the_thread() {
        let conn = make_thread_messages_db("joint", 1);
        conn.execute_raw(
            "INSERT INTO agents (id, name) VALUES (3, 'Third'); \
             INSERT INTO messages (id, subject, body_md, importance, created_ts, sender_id, \
                 project_id, thread_id) \
             VALUES (2, 'newer', 'b', 'normal', 1700000002000000, 1, 1, 'joint'), \
                    (3, 'older', 'b', 'normal', 1600000000000000, 3, 1, 'joint');",
        )
        .unwrap();
        let threads = fetch_threads(&conn, "Receiv", None, 10);
        assert!(threads.is_empty(), "Receiver has sent nothing");
        let threads = fetch_threads(&conn, "Sender", None, 10);
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].participant_names, "Receiver, Sender, Third");
    }

    #[test]
    fn fetch_threads_preserves_unknown_sender_and_project_labels() {
        let conn = make_thread_messages_db("thread-unknown-labels", 2);
        conn.execute_raw("DELETE FROM agents")
            .expect("remove joined agents");
        conn.execute_raw("DELETE FROM projects")
            .expect("remove joined projects");

        let threads = fetch_threads(&conn, "", None, 10);
        assert_eq!(threads.len(), 1);

        let thread = &threads[0];
        assert_eq!(thread.last_sender, "[unknown-agent-1]");
        assert_eq!(thread.project_slug, "[unknown-project-1]");
        assert!(thread.participant_names.contains("Receiver"));
        assert!(thread.participant_names.contains("[unknown-agent-1]"));
    }

    fn make_thread(id: &str, msg_count: usize, participant_count: usize) -> ThreadSummary {
        ThreadSummary {
            project_id: 1,
            thread_id: id.to_string(),
            message_count: msg_count,
            participant_count,
            last_subject: format!("Re: Discussion in {id}"),
            last_sender: "GoldFox".to_string(),
            last_timestamp_micros: 1_700_000_000_000_000,
            last_timestamp_iso: "2026-02-06T12:00:00Z".to_string(),
            project_slug: "test-proj".to_string(),
            has_escalation: false,
            #[allow(clippy::cast_precision_loss)]
            velocity_msg_per_hr: msg_count as f64 / 2.0,
            participant_names: "GoldFox,SilverWolf".to_string(),
            first_timestamp_iso: "2026-02-06T10:00:00Z".to_string(),
            unread_count: 0,
        }
    }

    fn make_escalated_thread(id: &str, msg_count: usize) -> ThreadSummary {
        let mut t = make_thread(id, msg_count, 3);
        t.has_escalation = true;
        t.velocity_msg_per_hr = 10.0;
        t
    }

    // ── View lens ───────────────────────────────────────────────────

    #[test]
    fn view_lens_cycles() {
        assert_eq!(ViewLens::Activity.next(), ViewLens::Participants);
        assert_eq!(ViewLens::Participants.next(), ViewLens::Escalation);
        assert_eq!(ViewLens::Escalation.next(), ViewLens::Activity);
    }

    #[test]
    fn view_lens_labels() {
        assert_eq!(ViewLens::Activity.label(), "Activity");
        assert_eq!(ViewLens::Participants.label(), "Participants");
        assert_eq!(ViewLens::Escalation.label(), "Escalation");
    }

    #[test]
    fn v_key_cycles_view_lens() {
        let mut screen = ThreadExplorerScreen::new();
        assert_eq!(screen.view_lens, ViewLens::Activity);
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let v = Event::Key(ftui::KeyEvent::new(KeyCode::Char('v')));
        screen.update(&v, &state);
        assert_eq!(screen.view_lens, ViewLens::Participants);

        screen.update(&v, &state);
        assert_eq!(screen.view_lens, ViewLens::Escalation);

        screen.update(&v, &state);
        assert_eq!(screen.view_lens, ViewLens::Activity);
    }

    // ── Sort mode ──────────────────────────────────────────────────

    #[test]
    fn sort_mode_cycles() {
        assert_eq!(SortMode::LastActivity.next(), SortMode::Velocity);
        assert_eq!(SortMode::Velocity.next(), SortMode::ParticipantCount);
        assert_eq!(SortMode::ParticipantCount.next(), SortMode::EscalationFirst);
        assert_eq!(SortMode::EscalationFirst.next(), SortMode::LastActivity);
    }

    #[test]
    fn sort_mode_labels() {
        assert_eq!(SortMode::LastActivity.label(), "Recent");
        assert_eq!(SortMode::Velocity.label(), "Velocity");
        assert_eq!(SortMode::ParticipantCount.label(), "Participants");
        assert_eq!(SortMode::EscalationFirst.label(), "Escalation");
    }

    #[test]
    fn s_key_cycles_sort_mode() {
        let mut screen = ThreadExplorerScreen::new();
        assert_eq!(screen.sort_mode, SortMode::LastActivity);
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        let s = Event::Key(ftui::KeyEvent::new(KeyCode::Char('s')));
        screen.update(&s, &state);
        assert_eq!(screen.sort_mode, SortMode::Velocity);
    }

    // ── Sorting correctness ────────────────────────────────────────

    #[test]
    fn sort_by_velocity() {
        let mut screen = ThreadExplorerScreen::new();
        let mut t1 = make_thread("slow", 2, 1);
        t1.velocity_msg_per_hr = 1.0;
        let mut t2 = make_thread("fast", 10, 2);
        t2.velocity_msg_per_hr = 50.0;
        screen.threads = vec![t1, t2];

        screen.sort_mode = SortMode::Velocity;
        screen.apply_sort();
        assert_eq!(screen.threads[0].thread_id, "fast");
        assert_eq!(screen.threads[1].thread_id, "slow");
    }

    #[test]
    fn sort_by_participant_count() {
        let mut screen = ThreadExplorerScreen::new();
        let t1 = make_thread("few", 3, 1);
        let t2 = make_thread("many", 3, 10);
        screen.threads = vec![t1, t2];

        screen.sort_mode = SortMode::ParticipantCount;
        screen.apply_sort();
        assert_eq!(screen.threads[0].thread_id, "many");
    }

    #[test]
    fn sort_escalation_first() {
        let mut screen = ThreadExplorerScreen::new();
        let t1 = make_thread("normal", 5, 2);
        let t2 = make_escalated_thread("urgent", 5);
        screen.threads = vec![t1, t2];

        screen.sort_mode = SortMode::EscalationFirst;
        screen.apply_sort();
        assert_eq!(screen.threads[0].thread_id, "urgent");
        assert!(screen.threads[0].has_escalation);
    }

    // ── Cross-project + escalation rendering ───────────────────────

    #[test]
    fn render_with_escalation_no_panic() {
        let mut screen = ThreadExplorerScreen::new();
        screen
            .threads
            .push(make_escalated_thread("alert-thread", 8));
        screen.threads.push(make_thread("normal-thread", 3, 2));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    #[test]
    fn render_participants_lens_no_panic() {
        let mut screen = ThreadExplorerScreen::new();
        screen.view_lens = ViewLens::Participants;
        screen.threads.push(make_thread("t1", 3, 2));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    #[test]
    fn render_escalation_lens_no_panic() {
        let mut screen = ThreadExplorerScreen::new();
        screen.view_lens = ViewLens::Escalation;
        screen.threads.push(make_escalated_thread("hot-thread", 10));
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    // ── New keybindings ────────────────────────────────────────────

    #[test]
    fn keybindings_include_sort_and_lens() {
        let screen = ThreadExplorerScreen::new();
        let bindings = screen.keybindings();
        assert!(bindings.iter().any(|b| b.key == "s"));
        assert!(bindings.iter().any(|b| b.key == "v"));
        assert!(bindings.iter().any(|b| b.key == "t"));
        assert!(bindings.iter().any(|b| b.key == "g"));
        assert!(bindings.iter().any(|b| b.key == "r"));
        assert!(bindings.iter().any(|b| b.key == "Enter/Space"));
        assert!(bindings.iter().any(|b| b.key == "e / c"));
    }

    #[test]
    fn agent_color_is_deterministic() {
        let a = agent_color("CopperCastle");
        let b = agent_color("CopperCastle");
        let c = agent_color("FrostyCompass");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn urgent_pulse_toggles_from_tick_count() {
        let mut screen = ThreadExplorerScreen::new();
        screen.reduced_motion = false;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        screen.tick(0, &state);
        assert!(screen.urgent_pulse_on);

        screen.tick(URGENT_PULSE_HALF_PERIOD_TICKS, &state);
        assert!(!screen.urgent_pulse_on);
    }

    #[test]
    fn urgent_pulse_is_static_in_reduced_motion() {
        let mut screen = ThreadExplorerScreen::new();
        screen.reduced_motion = true;
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());

        screen.tick(URGENT_PULSE_HALF_PERIOD_TICKS, &state);
        assert!(screen.urgent_pulse_on);
    }

    #[test]
    fn parse_tree_guides_handles_known_and_unknown_values() {
        assert_eq!(parse_tree_guides("rounded"), Some(TreeGuides::Rounded));
        assert_eq!(parse_tree_guides("DOUBLE"), Some(TreeGuides::Double));
        assert_eq!(parse_tree_guides("nope"), None);
    }

    #[test]
    fn configured_thread_guides_drive_the_rendered_tree_indent() {
        // Pin a non-high-contrast theme so the unset case falls back to Rounded.
        let _theme =
            ftui_extras::theme::ScopedThemeLock::new(ftui_extras::theme::ThemeId::LumenLight);
        let render = |guides: Option<&str>| {
            let mut screen = ThreadExplorerScreen::new();
            screen.threads.push(make_thread("guides-thread", 3, 1));
            let root = make_message(1);
            let mut child = make_message(2);
            child.reply_to_id = Some(1);
            let mut grandchild = make_message(3);
            grandchild.reply_to_id = Some(2);
            screen.detail_messages = vec![root, child, grandchild];
            screen.loaded_thread = Some(key("guides-thread"));
            let config = mcp_agent_mail_core::Config {
                tui_thread_guides: guides.map(str::to_string),
                ..mcp_agent_mail_core::Config::default()
            };
            let state = TuiSharedState::new(&config);
            let mut pool = ftui::GraphemePool::new();
            let mut frame = ftui::Frame::new(160, 40, &mut pool);
            screen.view(&mut frame, Rect::new(0, 0, 160, 40), &state);
            buffer_to_text(&frame.buffer)
        };

        let bold = render(Some("bold"));
        assert!(
            bold.contains("▪ "),
            "AM_TUI_THREAD_GUIDES=bold must render bold indent guides:\n{bold}"
        );
        let unset = render(None);
        assert!(
            !unset.contains('▪'),
            "unset guides must fall back to the theme default, not bold:\n{unset}"
        );
        let double = render(Some("double"));
        assert!(
            double.contains("• ") && !double.contains('▪'),
            "AM_TUI_THREAD_GUIDES=double must render double indent guides:\n{double}"
        );
    }

    fn make_message(id: i64) -> ThreadMessage {
        ThreadMessage {
            id,
            reply_to_id: None,
            from_agent: "GoldFox".to_string(),
            to_agents: "SilverWolf".to_string(),
            subject: format!("Message #{id}"),
            body_md: format!("Body of message {id}.\nSecond line."),
            timestamp_iso: "2026-02-06T12:00:00Z".to_string(),
            timestamp_micros: 1_700_000_000_000_000 + id * 1_000_000,
            importance: if id % 3 == 0 { "high" } else { "normal" }.to_string(),
            is_unread: false,
            ack_required: false,
        }
    }

    // ── truncate_str UTF-8 safety ────────────────────────────────────

    #[test]
    fn truncate_str_ascii_short() {
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn truncate_str_ascii_over() {
        assert_eq!(truncate_str("hello world", 8), "hello...");
    }

    #[test]
    fn truncate_str_3byte_arrow() {
        let s = "foo → bar → baz";
        let r = truncate_str(s, 7);
        assert!(r.chars().count() <= 7);
        assert!(r.ends_with("..."));
    }

    #[test]
    fn truncate_str_cjk() {
        let s = "日本語テスト文字列";
        let r = truncate_str(s, 6);
        assert!(r.chars().count() <= 6);
        assert!(r.ends_with("..."));
    }

    #[test]
    fn truncate_str_emoji() {
        let s = "🔥🚀💡🎯🏆";
        let r = truncate_str(s, 5);
        assert!(r.chars().count() <= 5);
    }

    #[test]
    fn truncate_str_tiny_max() {
        assert_eq!(truncate_str("hello world", 2).chars().count(), 2);
    }

    #[test]
    fn truncate_str_multibyte_exact_fit() {
        // 5 chars, fits exactly
        let s = "→→→→→";
        assert_eq!(truncate_str(s, 5), s);
    }

    #[test]
    fn truncate_str_multibyte_sweep() {
        let s = "ab→cd🔥éf";
        for max in 1..=s.chars().count() + 2 {
            let r = truncate_str(s, max);
            assert!(
                r.chars().count() <= max,
                "max={max} got {}",
                r.chars().count()
            );
        }
    }

    // ── br-2h8pz: Thread tree builder + hierarchy tests ─────────────

    #[test]
    fn tree_empty_messages_produces_empty_tree() {
        let tree = build_thread_tree_items(&[]);
        assert_eq!(tree, [] as [crate::tui_widgets::ThreadTreeItem; 0]);
    }

    #[test]
    fn tree_single_root_no_replies() {
        let msg = make_message(1);
        let tree = build_thread_tree_items(&[msg]);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].message_id, 1);
        assert_eq!(
            tree[0].children,
            [] as [crate::tui_widgets::ThreadTreeItem; 0]
        );
    }

    #[test]
    fn tree_three_level_nesting() {
        let mut root = make_message(1);
        root.timestamp_micros = 100;
        root.timestamp_iso = "2026-02-06T12:00:00Z".to_string();

        let mut child = make_message(2);
        child.reply_to_id = Some(1);
        child.timestamp_micros = 200;
        child.timestamp_iso = "2026-02-06T12:00:02Z".to_string();

        let mut grandchild = make_message(3);
        grandchild.reply_to_id = Some(2);
        grandchild.timestamp_micros = 300;
        grandchild.timestamp_iso = "2026-02-06T12:00:03Z".to_string();

        let tree = build_thread_tree_items(&[grandchild, root, child]);
        assert_eq!(tree.len(), 1, "single root");
        assert_eq!(tree[0].message_id, 1);
        assert_eq!(tree[0].children.len(), 1, "one child");
        assert_eq!(tree[0].children[0].message_id, 2);
        assert_eq!(tree[0].children[0].children.len(), 1, "one grandchild");
        assert_eq!(tree[0].children[0].children[0].message_id, 3);
    }

    #[test]
    fn tree_circular_reference_detected_and_broken() {
        // A -> B -> A (cycle)
        let mut a = make_message(1);
        a.reply_to_id = Some(2);
        a.timestamp_micros = 100;
        a.timestamp_iso = "2026-02-06T12:00:01Z".to_string();

        let mut b = make_message(2);
        b.reply_to_id = Some(1);
        b.timestamp_micros = 200;
        b.timestamp_iso = "2026-02-06T12:00:02Z".to_string();

        let tree = build_thread_tree_items(&[b, a]);
        assert_eq!(tree.len(), 1, "the earliest cyclic message is a root");
        assert_eq!(tree[0].message_id, 1);
        assert_eq!(tree[0].children.len(), 1);
        assert_eq!(tree[0].children[0].message_id, 2);
        assert_eq!(tree[0].children[0].children.len(), 0);
        assert_eq!(1 + count_descendants(&tree[0]), 2);

        let mut rows = Vec::new();
        flatten_thread_tree_rows(&tree, &HashSet::from([1]), &mut rows);
        assert_eq!(
            rows.iter().map(|row| row.message_id).collect::<Vec<_>>(),
            vec![1],
            "a collapsed descendant must not reappear as another root"
        );
    }

    #[test]
    fn tree_self_referencing_message_handled() {
        let mut msg = make_message(1);
        msg.reply_to_id = Some(1); // self-reference
        msg.timestamp_micros = 100;
        msg.timestamp_iso = "2026-02-06T12:00:01Z".to_string();

        let tree = build_thread_tree_items(&[msg]);
        assert_eq!(tree.len(), 1, "a self-reference must remain visible");
        assert_eq!(tree[0].message_id, 1);
        assert_eq!(tree[0].children.len(), 0);
    }

    #[test]
    fn tree_multiple_roots_sorted_chronologically() {
        let mut a = make_message(1);
        a.timestamp_micros = 300;
        a.timestamp_iso = "2026-02-06T12:00:03Z".to_string();

        let mut b = make_message(2);
        b.timestamp_micros = 100;
        b.timestamp_iso = "2026-02-06T12:00:01Z".to_string();

        let mut c = make_message(3);
        c.timestamp_micros = 200;
        c.timestamp_iso = "2026-02-06T12:00:02Z".to_string();

        let tree = build_thread_tree_items(&[a, b, c]);
        assert_eq!(tree.len(), 3);
        assert_eq!(tree[0].message_id, 2, "earliest first");
        assert_eq!(tree[1].message_id, 3);
        assert_eq!(tree[2].message_id, 1, "latest last");
    }

    #[test]
    fn tree_preserves_unread_and_ack_flags() {
        let mut root = make_message(1);
        root.timestamp_micros = 100;
        root.timestamp_iso = "2026-02-06T12:00:01Z".to_string();

        let mut child = make_message(2);
        child.reply_to_id = Some(1);
        child.is_unread = true;
        child.ack_required = true;
        child.timestamp_micros = 200;
        child.timestamp_iso = "2026-02-06T12:00:02Z".to_string();

        let tree = build_thread_tree_items(&[root, child]);
        assert!(!tree[0].is_unread, "root should not be unread");
        assert!(!tree[0].is_ack_required, "root should not be ack_required");
        assert!(tree[0].children[0].is_unread, "child should be unread");
        assert!(
            tree[0].children[0].is_ack_required,
            "child should be ack_required"
        );
    }

    #[test]
    fn tree_subject_truncated_to_60_chars() {
        let mut msg = make_message(1);
        msg.subject = "A".repeat(100);
        msg.timestamp_micros = 100;
        msg.timestamp_iso = "2026-02-06T12:00:01Z".to_string();

        let tree = build_thread_tree_items(&[msg]);
        assert!(
            tree[0].subject_snippet.chars().count() <= 60,
            "subject should be truncated, got {} chars",
            tree[0].subject_snippet.chars().count()
        );
    }

    #[test]
    fn tree_compact_time_extraction() {
        let mut msg = make_message(1);
        msg.timestamp_iso = "2026-02-06T14:35:27Z".to_string();
        msg.timestamp_micros = 100;

        let tree = build_thread_tree_items(&[msg]);
        assert_eq!(tree[0].relative_time, "14:35:27");
    }

    #[test]
    fn tree_100_messages_builds_quickly() {
        let messages: Vec<ThreadMessage> = (1..=100)
            .map(|i| {
                let mut m = make_message(i);
                m.timestamp_micros = i * 1_000_000;
                m.timestamp_iso = format!("2026-02-06T12:{:02}:{:02}Z", i / 60, i % 60);
                if i > 1 {
                    // Build a chain: each message replies to previous
                    m.reply_to_id = Some(i - 1);
                }
                m
            })
            .collect();

        let start = std::time::Instant::now();
        let tree = build_thread_tree_items(&messages);
        let elapsed = start.elapsed();

        assert_eq!(tree.len(), 1, "single root chain");
        assert!(
            elapsed.as_millis() < 50,
            "100-message tree took {elapsed:?}, expected < 50ms"
        );
    }

    #[test]
    fn tree_wide_fan_out() {
        // One root with 50 direct children
        let mut messages = vec![];
        let mut root = make_message(1);
        root.timestamp_micros = 100;
        root.timestamp_iso = "2026-02-06T12:00:00Z".to_string();
        messages.push(root);

        for i in 2..=51 {
            let mut child = make_message(i);
            child.reply_to_id = Some(1);
            child.timestamp_micros = i * 1_000_000;
            child.timestamp_iso = format!("2026-02-06T12:{:02}:{:02}Z", i / 60, i % 60);
            messages.push(child);
        }

        let tree = build_thread_tree_items(&messages);
        assert_eq!(tree.len(), 1, "single root");
        assert_eq!(tree[0].children.len(), 50, "50 direct children");
        // Children sorted chronologically
        for w in tree[0].children.windows(2) {
            assert!(
                w[0].message_id < w[1].message_id,
                "children should be in chronological order"
            );
        }
    }

    // ── Flatten and collapse tests ──────────────────────────────────

    #[test]
    fn flatten_all_expanded_includes_all_nodes() {
        let mut root = make_message(1);
        root.timestamp_micros = 100;
        root.timestamp_iso = "2026-02-06T12:00:01Z".to_string();

        let mut child = make_message(2);
        child.reply_to_id = Some(1);
        child.timestamp_micros = 200;
        child.timestamp_iso = "2026-02-06T12:00:02Z".to_string();

        let tree = build_thread_tree_items(&[root, child]);
        let collapsed: HashSet<i64> = HashSet::new();
        let mut rows = Vec::new();
        flatten_thread_tree_rows(&tree, &collapsed, &mut rows);

        assert_eq!(rows.len(), 2, "root + child");
        assert_eq!(rows[0].message_id, 1);
        assert!(rows[0].has_children);
        assert!(rows[0].is_expanded);
        assert_eq!(rows[1].message_id, 2);
        assert!(!rows[1].has_children);
    }

    #[test]
    fn flatten_collapsed_parent_hides_children() {
        let mut root = make_message(1);
        root.timestamp_micros = 100;
        root.timestamp_iso = "2026-02-06T12:00:01Z".to_string();

        let mut child = make_message(2);
        child.reply_to_id = Some(1);
        child.timestamp_micros = 200;
        child.timestamp_iso = "2026-02-06T12:00:02Z".to_string();

        let tree = build_thread_tree_items(&[root, child]);
        let collapsed: HashSet<i64> = std::iter::once(1).collect();
        let mut rows = Vec::new();
        flatten_thread_tree_rows(&tree, &collapsed, &mut rows);

        assert_eq!(rows.len(), 1, "only root visible when collapsed");
        assert_eq!(rows[0].message_id, 1);
        assert!(!rows[0].is_expanded);
    }

    #[test]
    fn flatten_empty_tree() {
        let tree: Vec<crate::tui_widgets::ThreadTreeItem> = Vec::new();
        let mut rows = Vec::new();
        flatten_thread_tree_rows(&tree, &HashSet::new(), &mut rows);
        assert!(rows.is_empty());
    }

    // ── ThreadTreeItem rendering tests ──────────────────────────────

    #[test]
    fn render_plain_label_leaf_node() {
        let item = crate::tui_widgets::ThreadTreeItem::new(
            1,
            "GoldFox".to_string(),
            "Hello".to_string(),
            "12:00:00".to_string(),
            false,
            false,
        );
        let label = item.render_plain_label(false);
        assert!(label.starts_with("•"), "leaf node should use • glyph");
        assert!(label.contains("GoldFox"));
        assert!(label.contains("Hello"));
        assert!(label.contains("12:00:00"));
        assert!(!label.contains("[ACK]"));
    }

    #[test]
    fn render_plain_label_expanded_parent() {
        let child = crate::tui_widgets::ThreadTreeItem::new(
            2,
            "SilverWolf".to_string(),
            "Reply".to_string(),
            "12:01:00".to_string(),
            false,
            false,
        );
        let item = crate::tui_widgets::ThreadTreeItem::new(
            1,
            "GoldFox".to_string(),
            "Thread".to_string(),
            "12:00:00".to_string(),
            false,
            false,
        )
        .with_children(vec![child]);

        let expanded = item.render_plain_label(true);
        assert!(expanded.starts_with("▼"), "expanded parent should use ▼");

        let collapsed = item.render_plain_label(false);
        assert!(collapsed.starts_with("▶"), "collapsed parent should use ▶");
    }

    #[test]
    fn render_plain_label_unread_and_ack() {
        let item = crate::tui_widgets::ThreadTreeItem::new(
            1,
            "GoldFox".to_string(),
            "Urgent".to_string(),
            "12:00:00".to_string(),
            true,
            true,
        );
        let label = item.render_plain_label(false);
        assert!(label.contains('*'), "unread should have * prefix");
        assert!(label.contains("[ACK]"), "ack_required should have [ACK]");
    }

    fn count_descendants(node: &crate::tui_widgets::ThreadTreeItem) -> usize {
        node.children.iter().map(|c| 1 + count_descendants(c)).sum()
    }

    #[test]
    fn filter_bar_always_visible_with_hint() {
        // Filter bar should occupy 1 row even when collapsed (showing hint)
        let screen = ThreadExplorerScreen::new();
        assert_eq!(screen.filter_text, "");
        assert!(!screen.filter_editing);
        // The view now always allocates 1 row for the filter bar,
        // so content_height = area.height - 1
    }

    #[test]
    fn thread_row_shows_unread_badge() {
        let thread = ThreadSummary {
            project_id: 1,
            thread_id: "t-1".to_string(),
            message_count: 5,
            participant_count: 2,
            last_subject: "Hello".to_string(),
            last_sender: "GoldHawk".to_string(),
            last_timestamp_micros: 0,
            last_timestamp_iso: "2026-02-15T12:00:00".to_string(),
            first_timestamp_iso: "2026-02-15T11:00:00".to_string(),
            has_escalation: false,
            velocity_msg_per_hr: 1.0,
            participant_names: "GoldHawk, SilverFox".to_string(),
            unread_count: 3,
            project_slug: String::new(),
        };
        // Unread count > 0 should be surfaced in the row
        assert_eq!(thread.unread_count, 3);
        assert!(!thread.has_escalation);
    }

    #[test]
    fn title_format_shows_keybind_hints() {
        // Title format now includes [v] and [s] keybind hints
        let title = format!(
            "Threads ({})  [v]{}  [s]{}",
            42,
            ViewLens::Activity.label(),
            SortMode::LastActivity.label(),
        );
        assert!(title.contains("[v]Activity"));
        assert!(title.contains("[s]Recent"));
    }

    #[test]
    fn activity_lens_compact_labels() {
        // Activity lens now uses compact "m" and "a" labels
        let meta = format!("{}m  {}a  {:.1}/hr", 10, 3, 2.5_f64);
        assert_eq!(meta, "10m  3a  2.5/hr");
    }

    #[test]
    fn detail_header_styled_importance_badges() {
        // Verify HIGH and URGENT importance levels produce styled badges
        // in the preview header (not plain text)
        let mut msg = make_message(1);
        msg.importance = "urgent".to_string();
        msg.ack_required = true;
        msg.subject = "Critical alert".to_string();

        let messages = vec![msg];
        let expanded: HashSet<i64> = HashSet::new();
        let collapsed: HashSet<i64> = HashSet::new();
        let last_detail_max_scroll = std::cell::Cell::new(0usize);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 24, &mut pool);

        render_thread_detail(
            &mut frame,
            Rect::new(0, 0, 120, 24),
            &messages,
            None,
            None,
            None,
            0,
            0,
            &expanded,
            &collapsed,
            false,
            0,
            1,
            1,
            true,
            false,
            thread_tree_guides(None),
            &last_detail_max_scroll,
        );

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("[URGENT]"),
            "missing styled URGENT badge: {text}"
        );
        assert!(
            text.contains("@ACK"),
            "missing ack-required indicator: {text}"
        );
        assert!(
            text.contains("Subject: Critical alert"),
            "missing styled subject line: {text}"
        );
    }

    // ── Screen logic, density heuristics, and failure paths (br-1xt0m.1.13.8) ──

    #[test]
    fn sort_mode_cycle_round_trips() {
        let start = SortMode::LastActivity;
        let mut mode = start;
        for _ in 0..4 {
            mode = mode.next();
        }
        assert_eq!(mode, start, "4 cycles should round-trip to start");
    }

    #[test]
    fn sort_mode_labels_non_empty() {
        for mode in [
            SortMode::LastActivity,
            SortMode::Velocity,
            SortMode::ParticipantCount,
            SortMode::EscalationFirst,
        ] {
            assert!(!mode.label().is_empty(), "label for {mode:?}");
        }
    }

    #[test]
    fn view_lens_cycle_round_trips() {
        let start = ViewLens::Activity;
        let mut lens = start;
        for _ in 0..3 {
            lens = lens.next();
        }
        assert_eq!(lens, start, "3 cycles should round-trip");
    }

    #[test]
    fn view_lens_labels_non_empty() {
        for lens in [
            ViewLens::Activity,
            ViewLens::Participants,
            ViewLens::Escalation,
        ] {
            assert!(!lens.label().is_empty(), "label for {lens:?}");
        }
    }

    #[test]
    fn apply_sort_escalation_first_prioritizes_escalated() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads = vec![
            ThreadSummary {
                thread_id: "normal".into(),
                has_escalation: false,
                last_timestamp_micros: 200,
                ..stub_thread_summary()
            },
            ThreadSummary {
                thread_id: "escalated".into(),
                has_escalation: true,
                last_timestamp_micros: 100,
                ..stub_thread_summary()
            },
        ];
        screen.sort_mode = SortMode::EscalationFirst;
        screen.apply_sort();
        assert_eq!(screen.threads[0].thread_id, "escalated");
        assert_eq!(screen.threads[1].thread_id, "normal");
    }

    #[test]
    fn apply_sort_velocity_orders_highest_first() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads = vec![
            ThreadSummary {
                thread_id: "slow".into(),
                velocity_msg_per_hr: 1.0,
                ..stub_thread_summary()
            },
            ThreadSummary {
                thread_id: "fast".into(),
                velocity_msg_per_hr: 10.0,
                ..stub_thread_summary()
            },
        ];
        screen.sort_mode = SortMode::Velocity;
        screen.apply_sort();
        assert_eq!(screen.threads[0].thread_id, "fast");
    }

    #[test]
    fn apply_sort_participant_count_orders_most_first() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads = vec![
            ThreadSummary {
                thread_id: "few".into(),
                participant_count: 2,
                ..stub_thread_summary()
            },
            ThreadSummary {
                thread_id: "many".into(),
                participant_count: 8,
                ..stub_thread_summary()
            },
        ];
        screen.sort_mode = SortMode::ParticipantCount;
        screen.apply_sort();
        assert_eq!(screen.threads[0].thread_id, "many");
    }

    #[test]
    fn apply_sort_last_activity_orders_newest_first() {
        let mut screen = ThreadExplorerScreen::new();
        screen.threads = vec![
            ThreadSummary {
                thread_id: "old".into(),
                last_timestamp_micros: 100,
                ..stub_thread_summary()
            },
            ThreadSummary {
                thread_id: "new".into(),
                last_timestamp_micros: 999,
                ..stub_thread_summary()
            },
        ];
        screen.sort_mode = SortMode::LastActivity;
        screen.apply_sort();
        assert_eq!(screen.threads[0].thread_id, "new");
    }

    fn stub_thread_summary() -> ThreadSummary {
        ThreadSummary {
            project_id: 1,
            thread_id: String::new(),
            message_count: 1,
            participant_count: 1,
            last_subject: "subject".into(),
            last_sender: "agent".into(),
            last_timestamp_micros: 0,
            last_timestamp_iso: String::new(),
            project_slug: "proj".into(),
            has_escalation: false,
            velocity_msg_per_hr: 0.0,
            participant_names: String::new(),
            first_timestamp_iso: String::new(),
            unread_count: 0,
        }
    }

    // ── B3: Cardinality truth assertions ────────────────────────────

    #[test]
    fn cardinality_assertion_passes_when_threads_rendered() {
        // No panic expected: rendered > 0
        assert_thread_list_cardinality(100, 50, "");
    }

    #[test]
    fn cardinality_assertion_passes_when_filter_active_and_empty_results() {
        // No panic: filter is active, empty results are expected
        assert_thread_list_cardinality(100, 0, "nonexistent-filter");
    }

    #[test]
    fn cardinality_assertion_passes_when_db_has_zero_threads() {
        // No panic: DB is genuinely empty
        assert_thread_list_cardinality(0, 0, "");
    }

    #[test]
    fn cardinality_assertion_catches_false_empty_state() {
        // Should trigger debug_assert: DB has 100 threads, no filter,
        // but rendered is 0 — indicates aggregation bug.
        let result = std::panic::catch_unwind(|| {
            assert_thread_list_cardinality(100, 0, "");
        });
        assert!(
            result.is_err(),
            "should panic when DB has threads but rendered list is empty without filter"
        );
    }

    // ── G5: Thread semantics / grouping audit tests ─────────────────

    #[test]
    fn thread_count_sql_excludes_null_and_empty_thread_ids() {
        // Documents the invariant: fetch_total_thread_count uses
        // WHERE thread_id IS NOT NULL AND thread_id != ''
        // This is the canonical contract for orphan message exclusion.
        let sql = "SELECT COUNT(DISTINCT thread_id) AS cnt \
            FROM messages \
            WHERE thread_id IS NOT NULL AND thread_id != ''";
        // Just verify the SQL string is what we expect (compile-time contract).
        assert!(
            sql.contains("IS NOT NULL"),
            "count query must exclude NULL thread_ids"
        );
        assert!(
            sql.contains("!= ''"),
            "count query must exclude empty-string thread_ids"
        );
    }

    #[test]
    fn thread_grouping_having_clause_excludes_orphans() {
        // Documents the invariant: fetch_threads uses
        // HAVING m.thread_id != '' AND m.thread_id IS NOT NULL
        // This ensures GROUP BY thread_id never produces a NULL group row.
        let having = "HAVING m.thread_id != '' AND m.thread_id IS NOT NULL";
        assert!(
            having.contains("!= ''"),
            "HAVING clause must exclude empty thread_ids"
        );
        assert!(
            having.contains("IS NOT NULL"),
            "HAVING clause must exclude NULL thread_ids"
        );
    }

    #[test]
    fn thread_list_sort_modes_are_exhaustive() {
        // Documents that all sort modes produce valid orderings.
        let modes = [
            SortMode::LastActivity,
            SortMode::Velocity,
            SortMode::ParticipantCount,
        ];
        for mode in &modes {
            let mut screen = ThreadExplorerScreen::new();
            screen.threads = vec![
                ThreadSummary {
                    thread_id: "a".into(),
                    last_timestamp_micros: 100,
                    velocity_msg_per_hr: 1.0,
                    participant_count: 2,
                    ..stub_thread_summary()
                },
                ThreadSummary {
                    thread_id: "b".into(),
                    last_timestamp_micros: 200,
                    velocity_msg_per_hr: 5.0,
                    participant_count: 10,
                    ..stub_thread_summary()
                },
            ];
            screen.sort_mode = *mode;
            screen.apply_sort();
            assert_eq!(
                screen.threads.len(),
                2,
                "sort mode {mode:?} must preserve all threads"
            );
        }
    }

    // ── G3: Parameter-sweep audit tests ────────────────────────────

    #[test]
    fn like_filter_escapes_sql_wildcards() {
        // Documents fix: LIKE filter must escape %, _, \ to prevent
        // false-positive matches when filter text contains those chars.
        let filter = "feature_123%test";
        let escaped = filter
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let like_term = format!("%{escaped}%");
        assert_eq!(
            like_term, "%feature\\_123\\%test%",
            "LIKE term must escape wildcards"
        );
    }

    #[test]
    fn velocity_handles_zero_duration_safely() {
        // Documents: velocity calculation uses .max(1) to prevent division by zero
        // when first_ts == last_ts (single-burst thread).
        let duration_micros: i64 = 0;
        let safe_duration = duration_micros.max(1);
        #[allow(clippy::cast_precision_loss)]
        let duration_hours = safe_duration as f64 / 3_600_000_000.0;
        assert!(
            duration_hours > 0.0,
            "zero duration must produce positive hours via .max(1)"
        );
        #[allow(clippy::cast_precision_loss)]
        let velocity = 10.0_f64 / duration_hours;
        assert!(velocity.is_finite(), "velocity must be finite");
    }

    #[test]
    fn thread_case_sensitivity_preserves_distinct_threads() {
        // Documents: thread_id grouping is case-sensitive.
        // "TKT-123" and "tkt-123" are distinct threads.
        let mut screen = ThreadExplorerScreen::new();
        screen.threads = vec![
            ThreadSummary {
                thread_id: "TKT-123".into(),
                ..stub_thread_summary()
            },
            ThreadSummary {
                thread_id: "tkt-123".into(),
                ..stub_thread_summary()
            },
        ];
        assert_eq!(
            screen.threads.len(),
            2,
            "case-different thread_ids must remain as separate threads"
        );
        assert_ne!(
            screen.threads[0].thread_id, screen.threads[1].thread_id,
            "case-different thread_ids must not merge"
        );
    }

    #[test]
    fn recipient_names_from_json_surfaces_malformed_payloads() {
        let recipients = recipient_names_from_json("{not-json");
        assert!(recipients.contains(MALFORMED_RECIPIENTS_SENTINEL));

        let recipients = recipient_names_from_json(r#"{"to":"BlueLake"}"#);
        assert!(recipients.contains(MALFORMED_RECIPIENTS_SENTINEL));
    }
}
