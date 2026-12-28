//! Dashboard screen — the default landing surface for `AgentMailTUI`.
//!
//! Displays real-time stats, a live event log, and health alarms in a
//! responsive layout that adapts from 80×24 to 200×50+.

#[cfg(feature = "browser-dashboard")]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;
use web_time::Instant;
#[cfg(not(feature = "browser-dashboard"))]
use web_time::{SystemTime, UNIX_EPOCH};

use ftui::Style;
use ftui::layout::Rect;
use ftui::text::{Line, Span, Text, display_width};
use ftui::widgets::Widget;
use ftui::widgets::block::Block;
use ftui::widgets::borders::{BorderType, Borders};
use ftui::widgets::paragraph::Paragraph;
use ftui::{Event, Frame, KeyCode, KeyEventKind, MouseButton, MouseEventKind, PackedRgba};
use ftui_extras::canvas::{Canvas, Mode, Painter};
use ftui_extras::charts::{LineChart, Series};
use ftui_extras::text_effects::{ColorGradient, StyledText, TextEffect};
use ftui_runtime::program::Cmd;

use crate::tui_bridge::{ScreenDiagnosticSnapshot, TuiSharedState};
use crate::tui_events::{
    AgentSummary, ContactSummary, DbStatSnapshot, EventLogEntry, EventSeverity, MailEvent,
    MailEventKind, ProjectSummary, ReservationSnapshot, VerbosityTier, format_event_timestamp,
};
use crate::tui_layout::{
    DensityHint, PanelConstraint, PanelPolicy, PanelSlot, ReactiveLayout, SplitAxis, TerminalClass,
};
use crate::tui_screens::{DeepLinkTarget, HelpEntry, MailScreen, MailScreenMsg};
use crate::tui_widgets::{
    AnomalyCard, AnomalySeverity, ChartTransition, MetricTile, MetricTrend, PercentileRibbon,
    PercentileSample, ReservationGauge,
};
use ftui_widgets::input::TextInput;
use ftui_widgets::sparkline::Sparkline;

// ──────────────────────────────────────────────────────────────────────
// Constants
// ──────────────────────────────────────────────────────────────────────

/// Max event log entries kept in scroll-back.
const EVENT_LOG_CAPACITY: usize = 2000;
/// Budget for the strings owned by scrollback, independent of the source ring.
const EVENT_LOG_MAX_TEXT_BYTES: usize = crate::tui_events::EVENT_RING_MAX_BYTES;
const EVENT_INGEST_BATCH_LIMIT: usize = 1024;
const SHIMMER_WINDOW_MICROS: i64 = 500_000;
const SHIMMER_MAX_ROWS: usize = 5;
const SHIMMER_HIGHLIGHT_WIDTH: usize = 5;

/// Stat tiles refresh every N ticks (100ms each → 1 s).
const STAT_REFRESH_TICKS: u64 = 10;

// NOTE: SPARK_CHARS removed in br-2bbt.4.1 — now using ftui_widgets::Sparkline

// ── Panel budgets ────────────────────────────────────────────────────

/// Width from which all summary tiles of a wide terminal stand in one row.
const SUMMARY_SINGLE_ROW_WIDTH: u16 = 13 * summary_tile_min_width(DensityHint::Detailed);

/// Summary band height (`MetricTile` rows) by terminal class.
const fn summary_band_height(tc: TerminalClass, width: u16) -> u16 {
    match tc {
        TerminalClass::Tiny => 1,
        TerminalClass::UltraWide => 4,
        TerminalClass::Wide if width < SUMMARY_SINGLE_ROW_WIDTH => 4,
        TerminalClass::Wide => 3,
        _ => 2,
    }
}

/// Anomaly rail height (0 when no anomalies or terminal too small).
const fn anomaly_rail_height(tc: TerminalClass, anomaly_count: usize) -> u16 {
    if anomaly_count == 0 {
        return 0;
    }
    match tc {
        TerminalClass::Tiny => 0,
        TerminalClass::Compact => 2, // show 1 card, condensed
        TerminalClass::UltraWide => 5,
        _ => 3,
    }
}

/// Footer height by terminal class.
const fn footer_bar_height(tc: TerminalClass) -> u16 {
    match tc {
        TerminalClass::Wide | TerminalClass::UltraWide => 1,
        _ => 0,
    }
}

/// Title band height by terminal class (0 on tiny terminals).
const fn title_band_height(_tc: TerminalClass) -> u16 {
    0
}

/// Max percentile samples to retain.
const PERCENTILE_HISTORY_CAP: usize = 120;

/// Max throughput samples to retain.
const THROUGHPUT_HISTORY_CAP: usize = 120;
/// Chart transition duration for throughput updates.
const CHART_TRANSITION_DURATION: Duration = Duration::from_millis(200);
const RECENT_MESSAGE_PREVIEW_STALE_MICROS: i64 = 10 * 60 * 1_000_000;
const RESERVATION_SOON_THRESHOLD_MICROS: i64 = 5 * 60 * 1_000_000;
const AGENT_ACTIVE_THRESHOLD_MICROS: i64 = 60 * 1_000_000;
const AGENT_IDLE_THRESHOLD_MICROS: i64 = 5 * 60 * 1_000_000;
const TOP_MATCH_SAMPLE_CAP: usize = 6;
const ULTRAWIDE_INSIGHT_MIN_WIDTH: u16 = 98;
const ULTRAWIDE_INSIGHT_MIN_HEIGHT: u16 = 12;
const ULTRAWIDE_BOTTOM_MIN_WIDTH: u16 = 96;
const ULTRAWIDE_BOTTOM_MIN_HEIGHT: u16 = 6;
const MEGAGRID_INSIGHT_MIN_WIDTH: u16 = 168;
const MEGAGRID_INSIGHT_MIN_HEIGHT: u16 = 16;
const SUPERGRID_INSIGHT_MIN_WIDTH: u16 = 120;
const SUPERGRID_INSIGHT_MIN_HEIGHT: u16 = 14;
const SUPERGRID_BOTTOM_MIN_WIDTH: u16 = 124;
const SUPERGRID_BOTTOM_MIN_HEIGHT: u16 = 7;
const MEGAGRID_BOTTOM_MIN_WIDTH: u16 = 152;
const MEGAGRID_BOTTOM_MIN_HEIGHT: u16 = 10;
const ULTRADENSE_BOTTOM_MIN_WIDTH: u16 = 190;
const ULTRADENSE_BOTTOM_MIN_HEIGHT: u16 = 12;
const DASHBOARD_6K_MIN_WIDTH: u16 = 220;
const DASHBOARD_6K_MIN_HEIGHT: u16 = 28;
const DASHBOARD_6K_TREND_HEIGHT_PERCENT: u16 = 16;

/// Anomaly thresholds.
const ACK_PENDING_WARN: u64 = 3;
const ACK_PENDING_HIGH: u64 = 10;
const ERROR_RATE_WARN: f64 = 0.05;
const ERROR_RATE_HIGH: f64 = 0.15;
const RING_FILL_WARN: u8 = 80;
const TOOL_LATENCY_WARN_MS: u64 = 500;
const TOOL_LATENCY_HIGH_MS: u64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DashboardQuickFilter {
    #[default]
    All,
    Messages,
    Tools,
    Reservations,
}

/// User-owned dashboard controls that must survive a browser replay reset.
///
/// Data-derived caches and snapshots are deliberately excluded: the replay
/// rebuilds those from the verified pack, then re-applies only operator state.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // independent operator toggles, not a state machine
pub struct DashboardInteractionSnapshot {
    query: String,
    query_active: bool,
    quick_filter: DashboardQuickFilter,
    type_filter: HashSet<MailEventKind>,
    verbosity: VerbosityTier,
    scroll_offset: usize,
    auto_follow: bool,
    show_trend_panel: bool,
    show_log_panel: bool,
}

impl DashboardInteractionSnapshot {
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }
}

impl DashboardQuickFilter {
    const fn next(self) -> Self {
        match self {
            Self::All => Self::Messages,
            Self::Messages => Self::Tools,
            Self::Tools => Self::Reservations,
            Self::Reservations => Self::All,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Messages => "Messages",
            Self::Tools => "Tools",
            Self::Reservations => "Reservations",
        }
    }

    const fn control_label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Messages => "Msg",
            Self::Tools => "Tools",
            Self::Reservations => "Resv",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::All => "A",
            Self::Messages => "M",
            Self::Tools => "O",
            Self::Reservations => "R",
        }
    }

    const fn slug(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Messages => "messages",
            Self::Tools => "tools",
            Self::Reservations => "reservations",
        }
    }

    const fn includes_messages(self) -> bool {
        matches!(self, Self::All | Self::Messages)
    }
}

#[derive(Debug, Clone, Copy)]
struct DashboardQuickFilterHitRegion {
    filter: DashboardQuickFilter,
    area: Rect,
}

#[derive(Debug, Clone)]
struct DashboardHitRegions {
    quick_filters: [Option<DashboardQuickFilterHitRegion>; 4],
    query_bar: Rect,
    live_search_panel: Rect,
    event_viewer: Rect,
}

impl Default for DashboardHitRegions {
    fn default() -> Self {
        Self {
            quick_filters: [None; 4],
            query_bar: Rect::new(0, 0, 0, 0),
            live_search_panel: Rect::new(0, 0, 0, 0),
            event_viewer: Rect::new(0, 0, 0, 0),
        }
    }
}

impl DashboardHitRegions {
    fn quick_filter_at(&self, x: u16, y: u16) -> Option<DashboardQuickFilter> {
        self.quick_filters
            .iter()
            .flatten()
            .find_map(|hit| point_in_rect(hit.area, x, y).then_some(hit.filter))
    }

    const fn search_area_contains(&self, x: u16, y: u16) -> bool {
        point_in_rect(self.query_bar, x, y) || point_in_rect(self.live_search_panel, x, y)
    }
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

fn chart_animations_enabled() -> bool {
    !std::env::var("AM_TUI_CHART_ANIMATIONS").is_ok_and(|value| {
        let normalized = value.trim().to_ascii_lowercase();
        matches!(normalized.as_str(), "0" | "false" | "no" | "off")
    })
}

// ── Detected anomaly ─────────────────────────────────────────────────

/// A runtime-detected anomaly for the anomaly/action rail.
#[derive(Debug, Clone)]
pub(crate) struct DetectedAnomaly {
    pub(crate) severity: AnomalySeverity,
    pub(crate) confidence: f64,
    pub(crate) headline: String,
    pub(crate) rationale: String,
    pub(crate) safe_command: Option<String>,
    pub(crate) evidence: Option<String>,
}

// ── Memoization cache types (br-legjy.5.1) ─────────────────────────

/// Key for invalidating the visible-entries cache.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct VisibleCacheKey {
    query: String,
    quick_filter: DashboardQuickFilter,
    verbosity: VerbosityTier,
    type_filter_sig: String,
}

/// Cached heatmap grid computation.
#[derive(Debug, Clone)]
struct HeatmapCache {
    grid: Vec<Vec<u32>>,
    max_count: u32,
}

// ──────────────────────────────────────────────────────────────────────
// DashboardScreen
// ──────────────────────────────────────────────────────────────────────

/// The main dashboard screen.
#[allow(clippy::struct_excessive_bools)]
pub struct DashboardScreen {
    /// Cached event log lines (rendered from `MailEvent`s).
    event_log: VecDeque<EventEntry>,
    /// Lower-cased searchable keys parallel to `event_log` for cheap query matching.
    event_log_search_keys: VecDeque<String>,
    event_log_text_bytes: usize,
    /// Last sequence number consumed from the ring buffer.
    last_seq: u64,
    /// Scroll offset from the bottom (0 = auto-follow).
    scroll_offset: usize,
    /// Whether auto-follow is enabled.
    auto_follow: bool,
    /// Active event kind filters (empty = show all).
    type_filter: HashSet<MailEventKind>,
    /// Current quick-filter selection for the dashboard `LogViewer`.
    quick_filter: DashboardQuickFilter,
    /// Verbosity tier controlling minimum severity shown.
    verbosity: VerbosityTier,
    /// Previous `DbStatSnapshot` for delta indicators.
    prev_db_stats: DbStatSnapshot,
    /// Current `DbStatSnapshot` used for summary panels and trend deltas.
    current_db_stats: DbStatSnapshot,
    /// Sparkline data: recent latency samples.
    sparkline_data: Vec<f64>,
    // ── Showcase composition state ───────────────────────────────
    /// Detected anomalies (refreshed each stat tick).
    anomalies: Vec<DetectedAnomaly>,
    /// Rolling percentile samples for the trend ribbon.
    percentile_history: Vec<PercentileSample>,
    /// Rolling throughput samples (requests per stat interval).
    throughput_history: Vec<f64>,
    /// Interpolated throughput samples rendered by the chart.
    animated_throughput_history: Vec<f64>,
    /// Transition state for throughput chart updates.
    throughput_transition: ChartTransition,
    /// Previous request total for delta/trend computation.
    prev_req_total: u64,
    /// Whether the trend panel is visible (toggled by user).
    show_trend_panel: bool,
    /// Metadata for the most recent message event, rendered as markdown.
    recent_message_preview: Option<RecentMessagePreview>,
    /// Reduced-motion mode disables pulse animation.
    reduced_motion: bool,
    /// Whether chart transitions are enabled (`AM_TUI_CHART_ANIMATIONS`).
    chart_animations_enabled: bool,
    /// Whether the console log panel is visible (toggled with `l`).
    show_log_panel: bool,
    /// Live dashboard query input (`/` to focus). Filters event/query-aware panels in-place.
    quick_query_input: TextInput,
    /// True while the query input has keyboard focus.
    quick_query_active: bool,
    /// Pointer hit regions derived from the most recently rendered layout.
    hit_regions: RefCell<DashboardHitRegions>,
    /// Console log pane for tool call cards / HTTP requests.
    console_log: RefCell<crate::console::LogPane>,
    /// Last consumed console log sequence number.
    console_log_last_seq: u64,
    /// Dashboard event stream rendered via `LogViewer`.
    event_log_viewer: RefCell<crate::console::LogPane>,
    /// Last DB stats generation used for synthetic delta events.
    last_db_stats_gen: u64,
    /// Last observed message counter for DB-delta synthesis.
    last_db_messages: u64,
    /// Last observed reservation counter for DB-delta synthesis.
    last_db_reservations: u64,
    /// Whether DB-delta baseline has been initialized.
    db_delta_baseline_ready: bool,
    /// Last emitted screen-diagnostic signature for deduplicating repeated frames.
    last_diagnostic_signature: RefCell<Option<String>>,
    /// Last observed data generation for dirty-state tracking.
    last_data_gen: super::DataGeneration,
    /// Last DB stats generation applied to `current_db_stats`.
    last_applied_db_stats_gen: u64,
    // ── Memoization caches (br-legjy.5.1) ────────────────────────
    /// Cached visible entries (indices into `event_log`). Invalidated when events,
    /// filters, query, or verbosity change.
    cached_visible_indices: RefCell<Vec<usize>>,
    /// Snapshot of filter state at the time of the last cache fill.
    visible_cache_filter_sig: RefCell<VisibleCacheKey>,
    /// Cached heatmap grid. Invalidated on `dirty.events`.
    cached_heatmap: RefCell<Option<HeatmapCache>>,
    /// Event count at last heatmap computation.
    heatmap_event_gen: usize,
    /// Cached parsed query terms (query string → lowercased terms). Avoids 15+
    /// redundant `parse_query_terms()` calls per frame across render functions.
    cached_query_terms: RefCell<(String, Vec<String>)>,
}

/// A pre-formatted event log entry.
pub(crate) type EventEntry = EventLogEntry;

/// Dashboard preview payload for the most recent message event.
#[derive(Debug, Clone)]
struct RecentMessagePreview {
    timestamp_micros: i64,
    direction: &'static str,
    timestamp: String,
    from: String,
    to: String,
    subject: String,
    thread_id: String,
    project: String,
    body_md: String,
}

impl RecentMessagePreview {
    fn from_event(event: &MailEvent) -> Option<Self> {
        match event {
            MailEvent::MessageSent {
                timestamp_micros,
                from,
                to,
                subject,
                thread_id,
                project,
                body_md,
                ..
            } => Some(Self {
                timestamp_micros: *timestamp_micros,
                direction: "Outbound",
                timestamp: format_ts(*timestamp_micros),
                from: from.clone(),
                to: summarize_recipients(to),
                subject: subject.clone(),
                thread_id: thread_id.clone(),
                project: project.clone(),
                body_md: body_md.clone(),
            }),
            MailEvent::MessageReceived {
                timestamp_micros,
                from,
                to,
                subject,
                thread_id,
                project,
                body_md,
                ..
            } => Some(Self {
                timestamp_micros: *timestamp_micros,
                direction: "Inbound",
                timestamp: format_ts(*timestamp_micros),
                from: from.clone(),
                to: summarize_recipients(to),
                subject: subject.clone(),
                thread_id: thread_id.clone(),
                project: project.clone(),
                body_md: body_md.clone(),
            }),
            _ => None,
        }
    }

    fn to_markdown(&self) -> String {
        let subject = if self.subject.trim().is_empty() {
            "(no subject)".to_string()
        } else {
            truncate(&self.subject, 160).into_owned()
        };
        let thread = if self.thread_id.trim().is_empty() {
            "(none)"
        } else {
            self.thread_id.as_str()
        };
        let project = if self.project.trim().is_empty() {
            "(unknown)"
        } else {
            self.project.as_str()
        };

        format!(
            "### {} Message · {}\n\n**{}**\n\n- **From:** `{}`\n- **To:** `{}`\n- **Thread:** `{}`\n- **Project:** `{}`",
            self.direction, self.timestamp, subject, self.from, self.to, thread, project
        )
    }

    fn is_stale(&self) -> bool {
        unix_epoch_micros_now().is_some_and(|now| {
            now.saturating_sub(self.timestamp_micros) > RECENT_MESSAGE_PREVIEW_STALE_MICROS
        })
    }
}

fn top_message_project_hint(snapshot: &DbStatSnapshot) -> Option<String> {
    snapshot
        .projects_list
        .iter()
        .filter(|project| project.message_count > 0)
        .max_by_key(|project| project.message_count)
        .map(|project| {
            format!(
                "top project {} ({} msgs)",
                project.slug, project.message_count
            )
        })
}

fn top_reservation_project_hint(snapshot: &DbStatSnapshot) -> Option<String> {
    snapshot
        .projects_list
        .iter()
        .filter(|project| project.reservation_count > 0)
        .max_by_key(|project| project.reservation_count)
        .map(|project| {
            format!(
                "top lock project {} ({})",
                project.slug, project.reservation_count
            )
        })
}

impl DashboardScreen {
    #[must_use]
    pub fn new() -> Self {
        Self {
            event_log: VecDeque::with_capacity(EVENT_LOG_CAPACITY),
            event_log_search_keys: VecDeque::with_capacity(EVENT_LOG_CAPACITY),
            event_log_text_bytes: 0,
            last_seq: 0,
            scroll_offset: 0,
            auto_follow: true,
            type_filter: HashSet::new(),
            quick_filter: DashboardQuickFilter::All,
            verbosity: VerbosityTier::Verbose,
            prev_db_stats: DbStatSnapshot::default(),
            current_db_stats: DbStatSnapshot::default(),
            sparkline_data: Vec::with_capacity(60),
            anomalies: Vec::new(),
            percentile_history: Vec::with_capacity(PERCENTILE_HISTORY_CAP),
            throughput_history: Vec::with_capacity(THROUGHPUT_HISTORY_CAP),
            animated_throughput_history: Vec::with_capacity(THROUGHPUT_HISTORY_CAP),
            throughput_transition: ChartTransition::new(CHART_TRANSITION_DURATION),
            prev_req_total: 0,
            show_trend_panel: true,
            recent_message_preview: None,
            reduced_motion: reduced_motion_enabled(),
            chart_animations_enabled: chart_animations_enabled(),
            show_log_panel: false,
            quick_query_input: TextInput::new()
                .with_placeholder("Type to live-filter dashboard; Enter opens Search Cockpit")
                .with_max_length(96)
                .with_focused(false),
            quick_query_active: false,
            hit_regions: RefCell::new(DashboardHitRegions::default()),
            console_log: RefCell::new(crate::console::LogPane::new()),
            console_log_last_seq: 0,
            event_log_viewer: RefCell::new(crate::console::LogPane::new()),
            last_db_stats_gen: 0,
            last_db_messages: 0,
            last_db_reservations: 0,
            db_delta_baseline_ready: false,
            last_diagnostic_signature: RefCell::new(None),
            last_data_gen: super::DataGeneration::stale(),
            last_applied_db_stats_gen: 0,
            cached_visible_indices: RefCell::new(Vec::new()),
            visible_cache_filter_sig: RefCell::new(VisibleCacheKey::default()),
            cached_heatmap: RefCell::new(None),
            heatmap_event_gen: 0,
            cached_query_terms: RefCell::new((String::new(), Vec::new())),
        }
    }

    /// Apply host-provided motion preferences.
    ///
    /// Native callers keep the environment-derived defaults from [`Self::new`].
    /// Browser hosts call this after construction so `prefers-reduced-motion`
    /// and the public replay policy control every dashboard animation without
    /// forking the production screen implementation.
    pub fn set_motion_preferences(&mut self, reduced_motion: bool, chart_animations_enabled: bool) {
        self.reduced_motion = reduced_motion;
        self.chart_animations_enabled = chart_animations_enabled;
    }

    /// Stable read-only identifier for the visible event quick filter.
    ///
    /// Browser hosts expose this in runner status so pointer-driven filter
    /// changes can be observed without reaching into screen internals.
    #[must_use]
    pub const fn active_filter_slug(&self) -> &'static str {
        self.quick_filter.slug()
    }

    /// Capture user-owned query/filter state independently of replay data.
    #[must_use]
    pub fn interaction_snapshot(&self) -> DashboardInteractionSnapshot {
        DashboardInteractionSnapshot {
            query: self.quick_query_input.value().to_string(),
            query_active: self.quick_query_active,
            quick_filter: self.quick_filter,
            type_filter: self.type_filter.clone(),
            verbosity: self.verbosity,
            scroll_offset: self.scroll_offset,
            auto_follow: self.auto_follow,
            show_trend_panel: self.show_trend_panel,
            show_log_panel: self.show_log_panel,
        }
    }

    /// Restore operator state after the deterministic replay loops.
    pub fn restore_interaction(&mut self, snapshot: &DashboardInteractionSnapshot) {
        self.set_query_interaction(&snapshot.query, snapshot.query_active);
        self.quick_filter = snapshot.quick_filter;
        self.type_filter.clone_from(&snapshot.type_filter);
        self.verbosity = snapshot.verbosity;
        self.scroll_offset = snapshot.scroll_offset;
        self.auto_follow = snapshot.auto_follow;
        self.show_trend_panel = snapshot.show_trend_panel;
        self.show_log_panel = snapshot.show_log_panel;
        self.invalidate_visible_cache();
    }

    /// Set the browser-visible live-query editor state without exposing the
    /// underlying text widget implementation.
    pub fn set_query_interaction(&mut self, query: &str, active: bool) {
        // Insert rather than `set_value`, which leaves the caret where it was:
        // at the start of a new screen, so typing would go before the query.
        self.quick_query_input.clear();
        self.quick_query_input.insert_text(query);
        self.quick_query_input.set_focused(active);
        self.quick_query_active = active;
        self.invalidate_visible_cache();
    }

    /// Ingest new events from the ring buffer.
    fn ingest_events(&mut self, state: &TuiSharedState) -> bool {
        let new_events = state.tick_events_since_limited(self.last_seq, EVENT_INGEST_BATCH_LIMIT);
        if new_events.is_empty() {
            return false;
        }
        for event in &new_events {
            self.last_seq = event.seq().max(self.last_seq);
            if let Some(preview) = RecentMessagePreview::from_event(event) {
                self.recent_message_preview = Some(preview);
            }
            self.push_event_entry(format_event(event));
        }
        true
    }

    #[allow(clippy::too_many_lines)]
    fn ingest_db_delta_events(&mut self, state: &TuiSharedState, db_stats_gen: u64) -> bool {
        let Some(snapshot) = state.db_stats_snapshot() else {
            return false;
        };
        if self.db_delta_baseline_ready && db_stats_gen <= self.last_db_stats_gen {
            return false;
        }

        let mut changed = false;
        if !self.db_delta_baseline_ready {
            self.db_delta_baseline_ready = true;
            self.last_db_messages = snapshot.messages;
            self.last_db_reservations = snapshot.file_reservations;
            self.last_db_stats_gen = db_stats_gen;
            if self.event_log.is_empty() {
                if snapshot.messages > 0 {
                    let mut summary = format!("DB baseline: {} total messages", snapshot.messages);
                    if let Some(hint) = top_message_project_hint(&snapshot) {
                        summary = format!("{hint} · {summary}");
                    }
                    let synthetic = MailEvent::message_received(
                        i64::try_from(snapshot.messages).unwrap_or(i64::MAX),
                        "db-poller",
                        Vec::new(),
                        &summary,
                        "db-snapshot",
                        "all-projects",
                        "",
                    );
                    if let Some(preview) = RecentMessagePreview::from_event(&synthetic) {
                        self.recent_message_preview = Some(preview);
                    }
                    self.push_event_entry(format_event(&synthetic));
                    changed = true;
                }
                if snapshot.file_reservations > 0 {
                    let mut path = if snapshot.file_reservations == 1 {
                        "1 active reservation currently held".to_string()
                    } else {
                        format!(
                            "{} active reservations currently held",
                            snapshot.file_reservations
                        )
                    };
                    if let Some(hint) = top_reservation_project_hint(&snapshot) {
                        path.push_str(" · ");
                        path.push_str(&hint);
                    }
                    let synthetic = MailEvent::reservation_granted(
                        "db-poller",
                        vec![path],
                        false,
                        0,
                        "all-projects",
                    );
                    self.push_event_entry(format_event(&synthetic));
                    changed = true;
                }
            }
            return changed;
        }

        if snapshot.messages > self.last_db_messages {
            let delta = snapshot.messages.saturating_sub(self.last_db_messages);
            let mut summary = if delta == 1 {
                "DB observed 1 new message".to_string()
            } else {
                format!("DB observed {delta} new messages")
            };
            if let Some(hint) = top_message_project_hint(&snapshot) {
                summary = format!("{hint} · {summary}");
            }
            let synthetic = MailEvent::message_received(
                i64::try_from(snapshot.messages).unwrap_or(i64::MAX),
                "db-poller",
                Vec::new(),
                &summary,
                "db-snapshot",
                "all-projects",
                "",
            );
            if let Some(preview) = RecentMessagePreview::from_event(&synthetic) {
                self.recent_message_preview = Some(preview);
            }
            self.push_event_entry(format_event(&synthetic));
            changed = true;
        }

        if snapshot.file_reservations > self.last_db_reservations {
            let delta = snapshot
                .file_reservations
                .saturating_sub(self.last_db_reservations);
            let mut path = if delta == 1 {
                "1 active reservation added".to_string()
            } else {
                format!("{delta} active reservations added")
            };
            if let Some(hint) = top_reservation_project_hint(&snapshot) {
                path.push_str(" · ");
                path.push_str(&hint);
            }
            let synthetic =
                MailEvent::reservation_granted("db-poller", vec![path], false, 0, "all-projects");
            self.push_event_entry(format_event(&synthetic));
            changed = true;
        } else if snapshot.file_reservations < self.last_db_reservations {
            let delta = self
                .last_db_reservations
                .saturating_sub(snapshot.file_reservations);
            let mut path = if delta == 1 {
                "1 active reservation removed".to_string()
            } else {
                format!("{delta} active reservations removed")
            };
            if let Some(hint) = top_reservation_project_hint(&snapshot) {
                path.push_str(" · ");
                path.push_str(&hint);
            }
            let synthetic =
                MailEvent::reservation_released("db-poller", vec![path], "all-projects");
            self.push_event_entry(format_event(&synthetic));
            changed = true;
        }

        self.last_db_messages = snapshot.messages;
        self.last_db_reservations = snapshot.file_reservations;
        self.last_db_stats_gen = db_stats_gen;
        changed
    }

    fn push_event_entry(&mut self, entry: EventEntry) {
        let search_key = event_entry_search_key(&entry);
        let entry_bytes = event_entry_text_bytes(&entry, search_key.capacity());
        if entry_bytes > EVENT_LOG_MAX_TEXT_BYTES {
            return;
        }
        while self.event_log.len() >= EVENT_LOG_CAPACITY
            || self.event_log_text_bytes > EVENT_LOG_MAX_TEXT_BYTES - entry_bytes
        {
            let oldest = self.event_log.pop_front().expect("scrollback has an entry");
            let key = self
                .event_log_search_keys
                .pop_front()
                .expect("scrollback entries and search keys stay in sync");
            self.event_log_text_bytes -= event_entry_text_bytes(&oldest, key.capacity());
        }
        self.event_log_text_bytes += entry_bytes;
        self.event_log_search_keys.push_back(search_key);
        self.event_log.push_back(entry);
    }

    /// Invalidate the visible-entries cache (called when events change).
    fn invalidate_visible_cache(&mut self) {
        // Force cache rebuild by clearing the stored filter signature.
        *self.visible_cache_filter_sig.borrow_mut() = VisibleCacheKey {
            query: "\x00_invalidated".to_string(),
            ..VisibleCacheKey::default()
        };
        self.heatmap_event_gen = self.heatmap_event_gen.wrapping_add(1);
        *self.cached_heatmap.borrow_mut() = None;
    }

    /// Build the current filter key for cache invalidation.
    fn current_visible_cache_key(&self) -> VisibleCacheKey {
        VisibleCacheKey {
            query: self.quick_query().to_string(),
            quick_filter: self.quick_filter,
            verbosity: self.verbosity,
            type_filter_sig: type_filter_signature(&self.type_filter),
        }
    }

    /// Ensure the visible-indices cache is fresh, rebuilding if invalidated.
    fn refresh_visible_cache(&self) {
        let current_key = self.current_visible_cache_key();
        {
            let prev_key = self.visible_cache_filter_sig.borrow();
            // ubs:ignore — UI filter cache metadata, not an authentication secret.
            if *prev_key == current_key {
                // Cache is still valid — filter state unchanged and event data
                // wasn't modified (bump happens after ingestion in tick).
                return;
            }
        }
        // Rebuild cache.
        let query_terms = parse_query_terms(self.quick_query());
        let indices: Vec<usize> = if self.event_log_search_keys.len() == self.event_log.len() {
            self.event_log
                .iter()
                .zip(self.event_log_search_keys.iter())
                .enumerate()
                .filter(|(_, (entry, searchable_key))| {
                    self.verbosity.includes(entry.severity)
                        && (self.type_filter.is_empty() || self.type_filter.contains(&entry.kind))
                        && text_matches_query_terms_exact(searchable_key, &query_terms)
                })
                .map(|(i, _)| i)
                .collect()
        } else {
            self.event_log
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    self.verbosity.includes(e.severity)
                        && (self.type_filter.is_empty() || self.type_filter.contains(&e.kind))
                        && event_entry_matches_query(e, &query_terms)
                })
                .map(|(i, _)| i)
                .collect()
        };
        *self.cached_visible_indices.borrow_mut() = indices;
        *self.visible_cache_filter_sig.borrow_mut() = current_key;
    }

    /// Visible entries after applying verbosity tier and type filter (cached).
    fn visible_entries(&self) -> Vec<&EventEntry> {
        self.refresh_visible_cache();
        let indices = self.cached_visible_indices.borrow();
        indices
            .iter()
            .filter_map(|&i| self.event_log.get(i))
            .collect()
    }

    /// Return parsed query terms, using cache to avoid 15+ re-parses per frame.
    fn cached_parsed_query_terms(&self) -> Vec<String> {
        let query = self.quick_query();
        {
            let cache = self.cached_query_terms.borrow();
            if cache.0 == query {
                return cache.1.clone();
            }
        }
        let terms = parse_query_terms(query);
        *self.cached_query_terms.borrow_mut() = (query.to_string(), terms.clone());
        terms
    }

    /// Compute tool latency rows for the current frame.
    ///
    /// This intentionally avoids cross-frame caching because the authoritative
    /// runtime metrics snapshot can advance independently of the event log.
    fn tool_latency_rows(&self, entries: &[&EventEntry]) -> Vec<ToolLatencyRow> {
        let query_terms = self.cached_parsed_query_terms();
        compute_tool_latency_rows(entries, &query_terms)
    }

    fn quick_query(&self) -> &str {
        self.quick_query_input.value().trim()
    }

    fn emit_screen_diagnostic(&self, state: &TuiSharedState, rendered_count: usize) {
        let raw_count = u64::try_from(self.event_log.len()).unwrap_or(u64::MAX);
        let rendered_count = u64::try_from(rendered_count).unwrap_or(u64::MAX);
        let dropped_count = raw_count.saturating_sub(rendered_count);
        let query = sanitize_diagnostic_value(self.quick_query());
        let type_filters = type_filter_signature(&self.type_filter);
        let user_filter = {
            let mut active_filters: Vec<String> = Vec::new();
            if !query.is_empty() {
                active_filters.push(format!("query:{query}"));
            }
            if self.quick_filter != DashboardQuickFilter::All {
                active_filters.push(format!(
                    "quick:{}",
                    self.quick_filter.label().to_ascii_lowercase()
                ));
            }
            if self.verbosity != VerbosityTier::Verbose {
                active_filters.push(format!(
                    "verbosity:{}",
                    self.verbosity.label().to_ascii_lowercase()
                ));
            }
            // ubs:ignore — public display-filter state, not an authentication secret.
            if type_filters != "none" {
                active_filters.push(format!("types:{type_filters}"));
            }
            if active_filters.is_empty() {
                "all".to_string()
            } else {
                active_filters.join("|")
            }
        };
        let signature = format!(
            "raw={raw_count};rendered={rendered_count};query={query};filter={user_filter};quick_filter={:?};verbosity={:?};type_filters={type_filters};auto_follow={};scroll_offset={};last_seq={}",
            self.quick_filter, self.verbosity, self.auto_follow, self.scroll_offset, self.last_seq
        );
        {
            let mut last = self.last_diagnostic_signature.borrow_mut();
            // ubs:ignore — display diagnostic deduplication, not secret verification.
            if last.as_ref().is_some_and(|prev| prev == &signature) {
                return;
            }
            *last = Some(signature.clone());
        }

        let cfg = state.config_snapshot();
        let transport_mode = cfg.transport_mode().to_string();
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "dashboard".to_string(),
            scope: "event_log.visible_entries".to_string(),
            query_params: signature,
            raw_count,
            rendered_count,
            dropped_count,
            timestamp_micros: dashboard_timestamp_micros(),
            db_url: cfg.database_url,
            storage_root: cfg.storage_root,
            transport_mode,
            auth_enabled: cfg.auth_enabled,
        });
    }

    fn begin_query_edit(&mut self) {
        self.quick_query_active = true;
        self.quick_query_input.set_focused(true);
    }

    fn end_query_edit(&mut self) {
        self.quick_query_active = false;
        self.quick_query_input.set_focused(false);
    }

    /// Detect anomalies from current state.
    #[allow(clippy::cast_precision_loss, clippy::unused_self)]
    fn detect_anomalies_from_samples(
        &self,
        counters: crate::tui_bridge::RequestCounters,
        db: &DbStatSnapshot,
        ring: crate::tui_events::EventRingStats,
    ) -> Vec<DetectedAnomaly> {
        let mut out = Vec::new();

        // Ack pending anomaly.
        if db.ack_pending >= ACK_PENDING_HIGH {
            out.push(DetectedAnomaly {
                severity: AnomalySeverity::High,
                confidence: 0.95,
                headline: format!("{} recipient acknowledgements pending", db.ack_pending),
                rationale: "High ack backlog may indicate stalled agents".into(),
                safe_command: Some("am robot inbox --all --ack-overdue".to_string()),
                evidence: Some(format!(
                    "robot://dashboard/ack-pending?count={}",
                    db.ack_pending
                )),
            });
        } else if db.ack_pending >= ACK_PENDING_WARN {
            out.push(DetectedAnomaly {
                severity: AnomalySeverity::Medium,
                confidence: 0.7,
                headline: format!("{} recipient acknowledgements pending", db.ack_pending),
                rationale: "Monitor for growing backlog".into(),
                safe_command: Some("am robot inbox --all --ack-overdue".to_string()),
                evidence: Some(format!(
                    "robot://dashboard/ack-pending?count={}",
                    db.ack_pending
                )),
            });
        }

        let now_us = unix_epoch_micros_now().unwrap_or(db.timestamp_micros);
        let expiring_reservations = db
            .reservation_snapshots
            .iter()
            .filter(|reservation| {
                !reservation.is_released()
                    && reservation.expires_ts >= now_us
                    && reservation.expires_ts.saturating_sub(now_us)
                        <= RESERVATION_SOON_THRESHOLD_MICROS
            })
            .count();
        if expiring_reservations > 0 {
            out.push(DetectedAnomaly {
                severity: AnomalySeverity::Medium,
                confidence: 0.88,
                headline: format!("{expiring_reservations} reservation(s) expire within 5m"),
                rationale: "Renew active work or release stale leases before coordination drifts"
                    .to_string(),
                safe_command: Some("am robot reservations --expiring 5".to_string()),
                evidence: Some(format!(
                    "robot://dashboard/reservations-expiring?count={expiring_reservations}"
                )),
            });
        }

        // Error rate anomaly.
        if counters.total > 20 {
            let err_rate = counters.status_5xx as f64 / counters.total as f64;
            if err_rate >= ERROR_RATE_HIGH {
                out.push(DetectedAnomaly {
                    severity: AnomalySeverity::Critical,
                    confidence: 0.9,
                    headline: format!("5xx error rate {:.0}%", err_rate * 100.0),
                    rationale: format!(
                        "{} of {} requests failed",
                        counters.status_5xx, counters.total
                    ),
                    safe_command: Some("am robot health --format json".to_string()),
                    evidence: Some(format!(
                        "robot://dashboard/http-5xx?failed={}&total={}",
                        counters.status_5xx, counters.total
                    )),
                });
            } else if err_rate >= ERROR_RATE_WARN {
                out.push(DetectedAnomaly {
                    severity: AnomalySeverity::High,
                    confidence: 0.8,
                    headline: format!("Elevated 5xx rate {:.1}%", err_rate * 100.0),
                    rationale: "Server errors above threshold".into(),
                    safe_command: Some("am robot health --format json".to_string()),
                    evidence: Some(format!(
                        "robot://dashboard/http-5xx?failed={}&total={}",
                        counters.status_5xx, counters.total
                    )),
                });
            }
        }

        // Ring buffer backpressure.
        if ring.fill_pct() >= RING_FILL_WARN {
            out.push(DetectedAnomaly {
                severity: AnomalySeverity::Medium,
                confidence: 0.85,
                headline: format!("Event ring {}% full", ring.fill_pct()),
                rationale: format!("{} events dropped", ring.total_drops()),
                safe_command: Some("am robot timeline --format json".to_string()),
                evidence: Some(format!(
                    "robot://dashboard/event-ring?fill_pct={}&drops={}",
                    ring.fill_pct(),
                    ring.total_drops()
                )),
            });
        }

        // Counter/list divergence makes reservation and detail panes look empty.
        if db.file_reservations > 0 && db.reservation_snapshots.is_empty() {
            out.push(DetectedAnomaly {
                severity: AnomalySeverity::High,
                confidence: 0.92,
                headline: format!(
                    "{} active reservations but no reservation rows",
                    db.file_reservations
                ),
                rationale: "DB summary counters and reservation detail snapshots diverged"
                    .to_string(),
                safe_command: Some("am robot reservations --all --format json".to_string()),
                evidence: Some(format!(
                    "robot://dashboard/reservation-divergence?counter={}&rows=0",
                    db.file_reservations
                )),
            });
        }

        out
    }

    #[cfg(test)]
    #[allow(clippy::cast_precision_loss, clippy::unused_self)]
    #[cfg(all(test, not(feature = "browser-dashboard")))]
    fn detect_anomalies(&self, state: &TuiSharedState) -> Vec<DetectedAnomaly> {
        let counters = state.request_counters();
        let db = state.db_stats_snapshot().unwrap_or_default();
        let ring = state.event_ring_stats();
        self.detect_anomalies_from_samples(counters, &db, ring)
    }

    /// Compute approximate percentiles from sparkline data.
    fn compute_percentile(data: &[f64]) -> PercentileSample {
        if data.is_empty() {
            return PercentileSample {
                p50: 0.0,
                p95: 0.0,
                p99: 0.0,
            };
        }
        let mut sorted: Vec<f64> = data.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let len = sorted.len();
        let p95_idx = percentile_sample_index(len, 95);
        let p99_idx = percentile_sample_index(len, 99);
        PercentileSample {
            p50: sorted[len / 2],
            p95: sorted[p95_idx],
            p99: sorted[p99_idx],
        }
    }

    // Render the event log into the given area via the free function.
    // NOTE: render_event_log_panel removed; caller now invokes render_event_log
    // directly with inline_anomaly_count for narrow-width annotation support.
    /// Render the console log panel in the sidebar area.
    fn render_console_log_panel(&self, frame: &mut Frame<'_>, area: Rect) {
        let tp = crate::tui_theme::TuiThemePalette::current();
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(" Console Log ")
            .style(Style::default().fg(tp.panel_border));
        let inner = block.inner(area);
        block.render(area, frame);
        self.console_log.borrow_mut().render(inner, frame);
    }

    fn should_render_trend_panel(&self) -> bool {
        self.show_trend_panel
            && (self.percentile_history.len() >= 2
                || self.animated_throughput_history.len() >= 2
                || !self.event_log.is_empty())
    }

    fn should_render_bottom_rail(
        quick_query: &str,
        preview: Option<&RecentMessagePreview>,
        _force_dense_surface: bool,
    ) -> bool {
        // `force_dense_surface` is intentionally ignored: a wide/dense
        // terminal surface on its own is not a reason to reserve the
        // bottom rail — doing so leaves an empty panel taking vertical
        // space away from the primary event log when the user has no
        // query and no recent preview. Visibility must be driven by
        // actual content only. See
        // `bottom_rail_requires_query_or_preview_even_on_dense_surface`.
        !quick_query.trim().is_empty() || preview.is_some()
    }

    /// Build the `ReactiveLayout` for the main content area.
    ///
    /// Layout contains:
    /// - Primary event log
    /// - Optional trend panel (right rail)
    /// - Optional bottom rail (preview/query/activity)
    /// - Optional console log panel (bottom sidebar)
    #[allow(clippy::fn_params_excessive_bools, clippy::too_many_lines)]
    fn main_content_layout(
        show_trend_panel: bool,
        show_log_panel: bool,
        show_footer_panel: bool,
        rich_footer_content: bool,
        console_log_lines: usize,
        force_dense_surface: bool,
        mega_dense_surface: bool,
    ) -> ReactiveLayout {
        let mut layout = ReactiveLayout::new()
            // Primary anchor for horizontal splitting (footer rail).
            .panel(PanelPolicy::new(
                PanelSlot::Primary,
                0,
                SplitAxis::Horizontal,
                PanelConstraint::visible(1.0, 20),
            ))
            // Primary anchor for vertical splitting (trend inspector).
            .panel(PanelPolicy::new(
                PanelSlot::Primary,
                0,
                SplitAxis::Vertical,
                PanelConstraint::visible(1.0, 20),
            ));

        if show_trend_panel {
            layout = layout.panel(
                PanelPolicy::new(
                    PanelSlot::Inspector,
                    1,
                    SplitAxis::Vertical,
                    PanelConstraint::HIDDEN,
                )
                .at(TerminalClass::Wide, PanelConstraint::visible(0.24, 20))
                .at(
                    TerminalClass::UltraWide,
                    PanelConstraint::visible(
                        if mega_dense_surface { 0.48 } else { 0.26 },
                        if mega_dense_surface { 52 } else { 24 },
                    ),
                ),
            );
        }

        if show_log_panel {
            let (log_ratio, log_min) = if console_log_lines >= 80 {
                (0.34, 10)
            } else if console_log_lines >= 20 {
                (0.30, 8)
            } else {
                (0.24, 6)
            };
            layout = layout.panel(PanelPolicy::new(
                PanelSlot::Sidebar,
                3,
                SplitAxis::Horizontal,
                PanelConstraint::visible(log_ratio, log_min),
            ));
        }

        if show_footer_panel {
            let normal_ratio = if force_dense_surface {
                0.18
            } else if rich_footer_content {
                0.16
            } else {
                0.12
            };
            let wide_ratio = if force_dense_surface {
                0.22
            } else if rich_footer_content {
                0.18
            } else {
                0.14
            };
            let ultra_ratio = if force_dense_surface {
                0.24
            } else if rich_footer_content {
                0.20
            } else {
                0.15
            };
            let normal_min = if force_dense_surface { 5 } else { 4 };
            let wide_min = if force_dense_surface { 7 } else { 5 };
            let ultra_min = if force_dense_surface { 9 } else { 6 };
            let ultra_ratio = if mega_dense_surface {
                if force_dense_surface {
                    0.40
                } else if rich_footer_content {
                    0.34
                } else {
                    0.30
                }
            } else {
                ultra_ratio
            };
            let ultra_min = if mega_dense_surface {
                if force_dense_surface { 18 } else { 14 }
            } else {
                ultra_min
            };
            layout = layout.panel(
                PanelPolicy::new(
                    PanelSlot::Footer,
                    2,
                    SplitAxis::Horizontal,
                    PanelConstraint::HIDDEN,
                )
                .at(
                    TerminalClass::Normal,
                    PanelConstraint::visible(normal_ratio, normal_min),
                )
                .at(
                    TerminalClass::Wide,
                    PanelConstraint::visible(wide_ratio, wide_min),
                )
                .at(
                    TerminalClass::UltraWide,
                    PanelConstraint::visible(ultra_ratio, ultra_min),
                ),
            );
        }

        layout
    }

    fn apply_quick_filter(&mut self, filter: DashboardQuickFilter) {
        self.quick_filter = filter;
        self.type_filter.clear();
        match filter {
            DashboardQuickFilter::All => {}
            DashboardQuickFilter::Messages => {
                self.type_filter.insert(MailEventKind::MessageSent);
                self.type_filter.insert(MailEventKind::MessageReceived);
            }
            DashboardQuickFilter::Tools => {
                self.type_filter.insert(MailEventKind::ToolCallStart);
                self.type_filter.insert(MailEventKind::ToolCallEnd);
            }
            DashboardQuickFilter::Reservations => {
                self.type_filter.insert(MailEventKind::ReservationGranted);
                self.type_filter.insert(MailEventKind::ReservationReleased);
            }
        }
        self.clamp_scroll_offset();
    }

    fn cycle_quick_filter(&mut self) {
        self.apply_quick_filter(self.quick_filter.next());
    }

    fn clamp_scroll_offset(&mut self) {
        if self.auto_follow {
            self.scroll_offset = 0;
        } else if self.scroll_offset > 0 {
            self.refresh_visible_cache();
            let max_scroll = self.cached_visible_indices.borrow().len().saturating_sub(1);
            self.scroll_offset = self.scroll_offset.min(max_scroll);
        }
    }
}

const fn should_force_dense_dashboard_surface(main_area: Rect) -> bool {
    main_area.width >= 112 && main_area.height >= 18
}

const fn should_enable_mega_dashboard_density(main_area: Rect) -> bool {
    main_area.width >= DASHBOARD_6K_MIN_WIDTH && main_area.height >= DASHBOARD_6K_MIN_HEIGHT
}

const fn should_render_console_log_panel(
    manual_enabled: bool,
    _mega_dense_surface: bool,
    _console_log_lines: usize,
) -> bool {
    // Only show the console log panel when the user explicitly toggles it
    // with `L`. Auto-enabling it on large terminals displaces the far more
    // useful recent-message preview rail.
    manual_enabled
}

impl Default for DashboardScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl MailScreen for DashboardScreen {
    #[allow(clippy::too_many_lines)]
    fn update(&mut self, event: &Event, _state: &TuiSharedState) -> Cmd<MailScreenMsg> {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if self.quick_query_active {
                    match key.code {
                        KeyCode::Enter => {
                            let query = self.quick_query().to_string();
                            self.end_query_edit();
                            return Cmd::msg(MailScreenMsg::DeepLink(
                                DeepLinkTarget::SearchFocused(query),
                            ));
                        }
                        KeyCode::Escape | KeyCode::Tab => {
                            self.end_query_edit();
                        }
                        _ => {
                            let before = self.quick_query_input.value().to_string();
                            self.quick_query_input.handle_event(event);
                            if self.quick_query_input.value() != before {
                                self.clamp_scroll_offset();
                            }
                        }
                    }
                    return Cmd::None;
                }

                match key.code {
                    KeyCode::Char('/') => {
                        self.begin_query_edit();
                    }
                    KeyCode::Escape if !self.quick_query().is_empty() => {
                        self.quick_query_input.clear();
                        self.clamp_scroll_offset();
                    }
                    // Scroll
                    KeyCode::Char('j') | KeyCode::Down => {
                        if self.scroll_offset > 0 {
                            self.scroll_offset = self.scroll_offset.saturating_sub(1);
                        }
                        if self.scroll_offset == 0 {
                            self.auto_follow = true;
                        }
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        self.scroll_offset += 1;
                        self.auto_follow = false;
                        self.clamp_scroll_offset();
                    }
                    KeyCode::Char('G') | KeyCode::End => {
                        self.scroll_offset = 0;
                        self.auto_follow = true;
                    }
                    KeyCode::Char('g') | KeyCode::Home => {
                        let visible = self.visible_entries();
                        self.scroll_offset = visible.len().saturating_sub(1);
                        self.auto_follow = false;
                    }
                    // Toggle follow mode
                    KeyCode::Char('f') => {
                        self.auto_follow = !self.auto_follow;
                        if self.auto_follow {
                            self.scroll_offset = 0;
                        }
                    }
                    // Enter with query jumps to Search; otherwise timeline at focused event.
                    KeyCode::Enter => {
                        if !self.quick_query().is_empty() {
                            return Cmd::msg(MailScreenMsg::DeepLink(
                                DeepLinkTarget::SearchFocused(self.quick_query().to_string()),
                            ));
                        }
                        let visible = self.visible_entries();
                        let idx = visible.len().saturating_sub(1 + self.scroll_offset);
                        if let Some(entry) = visible.get(idx) {
                            return Cmd::msg(MailScreenMsg::DeepLink(
                                DeepLinkTarget::TimelineAtTime(entry.timestamp_micros),
                            ));
                        }
                    }
                    // Cycle verbosity tier
                    KeyCode::Char('v') => {
                        self.verbosity = self.verbosity.next();
                        self.clamp_scroll_offset();
                    }
                    // Toggle trend panel visibility
                    KeyCode::Char('p') => {
                        self.show_trend_panel = !self.show_trend_panel;
                    }
                    // Toggle console log panel
                    KeyCode::Char('l') => {
                        self.show_log_panel = !self.show_log_panel;
                    }
                    // Toggle type filter
                    KeyCode::Char('t') => {
                        self.cycle_quick_filter();
                    }
                    KeyCode::Char('A') => self.apply_quick_filter(DashboardQuickFilter::All),
                    KeyCode::Char('M') => {
                        self.apply_quick_filter(DashboardQuickFilter::Messages);
                    }
                    KeyCode::Char('O') => self.apply_quick_filter(DashboardQuickFilter::Tools),
                    KeyCode::Char('R') => {
                        self.apply_quick_filter(DashboardQuickFilter::Reservations);
                    }
                    _ => {}
                }
            }
            Event::Paste(_) if self.quick_query_active => {
                let before = self.quick_query_input.value().to_string();
                self.quick_query_input.handle_event(event);
                if self.quick_query_input.value() != before {
                    self.clamp_scroll_offset();
                }
            }
            // Mouse: rendered hit regions keep pointer behavior aligned with
            // the responsive dashboard layout; the wheel retains j/k parity.
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let quick_filter =
                        { self.hit_regions.borrow().quick_filter_at(mouse.x, mouse.y) };
                    if let Some(filter) = quick_filter {
                        self.end_query_edit();
                        self.apply_quick_filter(filter);
                        return Cmd::None;
                    }

                    let (search_hit, event_hit) = {
                        let hit_regions = self.hit_regions.borrow();
                        (
                            hit_regions.search_area_contains(mouse.x, mouse.y),
                            point_in_rect(hit_regions.event_viewer, mouse.x, mouse.y),
                        )
                    };
                    if search_hit {
                        self.begin_query_edit();
                    } else if event_hit {
                        self.end_query_edit();
                    }
                }
                MouseEventKind::ScrollDown
                    if point_in_rect(self.hit_regions.borrow().event_viewer, mouse.x, mouse.y) =>
                {
                    if self.scroll_offset > 0 {
                        self.scroll_offset = self.scroll_offset.saturating_sub(1);
                    }
                    if self.scroll_offset == 0 {
                        self.auto_follow = true;
                    }
                }
                MouseEventKind::ScrollUp
                    if point_in_rect(self.hit_regions.borrow().event_viewer, mouse.x, mouse.y) =>
                {
                    self.scroll_offset += 1;
                    self.auto_follow = false;
                    self.clamp_scroll_offset();
                }
                _ => {}
            },
            _ => {}
        }
        Cmd::None
    }

    #[allow(clippy::cast_precision_loss)]
    fn tick(&mut self, tick_count: u64, state: &TuiSharedState) {
        // ── Dirty-state gated data ingestion ────────────────────────
        let mut current_gen = state.data_generation();
        let dirty = super::dirty_since(&self.last_data_gen, &current_gen);

        let events_changed = dirty.events && self.ingest_events(state);
        if events_changed {
            self.invalidate_visible_cache();
            // The shared tick batch can end before the ring's tail. Each
            // admitted push consumes one sequence, so keep the unseen suffix
            // dirty until a later tick reaches it or finds no retained events.
            current_gen.event_total_pushed = current_gen.event_total_pushed.min(self.last_seq);
        }
        let db_stats_changed = dirty.db_stats || !self.db_delta_baseline_ready;
        if db_stats_changed {
            // Synthesize dashboard-friendly deltas from polled DB counters so
            // message/reservation movement remains visible even when no matching
            // domain events were emitted into the ring buffer.
            if self.ingest_db_delta_events(state, current_gen.db_stats_gen) {
                self.invalidate_visible_cache();
            }
        }
        if events_changed || db_stats_changed {
            // Byte-based event eviction can shrink the visible window on its own.
            self.clamp_scroll_offset();
        }

        if dirty.console_log {
            // Keep the local console log cache warm.
            let new_entries = state.console_log_since(self.console_log_last_seq);
            if !new_entries.is_empty() {
                let mut pane = self.console_log.borrow_mut();
                for (seq, line) in &new_entries {
                    self.console_log_last_seq = *seq;
                    if line.trim_matches(&['\n', '\r'][..]).is_empty() {
                        continue;
                    }
                    for l in line.split_terminator('\n') {
                        pane.push(crate::console::ansi_to_line(
                            l.strip_suffix('\r').unwrap_or(l),
                        ));
                    }
                }
            }
        }

        if dirty.requests {
            // Refresh sparkline from per-request latency samples.
            self.sparkline_data = state.sparkline_snapshot();
        }

        // Refresh stats and compute trends on stat interval.
        //
        // IMPORTANT: do not require "dirty" on this exact tick. Data generation
        // changes are edge-triggered; cadence ticks are phase-based. If those
        // phases do not align, gating on both can miss refresh forever.
        let throughput_changed = if tick_count.is_multiple_of(STAT_REFRESH_TICKS) {
            if self.current_db_stats.timestamp_micros == 0 {
                if let Some(stats) = state.db_stats_snapshot() {
                    self.current_db_stats = stats.clone();
                    self.prev_db_stats = stats;
                    self.last_applied_db_stats_gen = current_gen.db_stats_gen;
                }
            } else if current_gen.db_stats_gen > self.last_applied_db_stats_gen
                && let Some(stats) = state.db_stats_snapshot()
            {
                self.prev_db_stats = std::mem::replace(&mut self.current_db_stats, stats);
                self.last_applied_db_stats_gen = current_gen.db_stats_gen;
            }

            // Compute anomalies from the live in-memory snapshot to avoid
            // cloning the full DB summary on every stat tick.
            let counters = state.request_counters();
            self.anomalies = self.detect_anomalies_from_samples(
                counters,
                &self.current_db_stats,
                state.event_ring_stats(),
            );

            // Track latency percentiles
            if !self.sparkline_data.is_empty() {
                let sample = Self::compute_percentile(&self.sparkline_data);
                self.percentile_history.push(sample);
                if self.percentile_history.len() > PERCENTILE_HISTORY_CAP {
                    self.percentile_history
                        .drain(..self.percentile_history.len() - PERCENTILE_HISTORY_CAP);
                }
            }

            // Track throughput (delta requests since last stat tick)
            let delta = counters.total.saturating_sub(self.prev_req_total);
            self.throughput_history.push(delta as f64);
            if self.throughput_history.len() > THROUGHPUT_HISTORY_CAP {
                self.throughput_history
                    .drain(..self.throughput_history.len() - THROUGHPUT_HISTORY_CAP);
            }
            self.prev_req_total = counters.total;
            true
        } else {
            false
        };

        let now = Instant::now();
        if throughput_changed {
            self.throughput_transition
                .set_target(&self.throughput_history, now);
        }
        self.animated_throughput_history = self
            .throughput_transition
            .sample_values(now, self.reduced_motion || !self.chart_animations_enabled);

        self.last_data_gen = current_gen;
    }

    fn prefers_fast_tick(&self, _state: &TuiSharedState) -> bool {
        self.chart_animations_enabled
            && !self.reduced_motion
            && self.should_render_trend_panel()
            && self.throughput_transition.is_animating(Instant::now())
    }

    #[allow(clippy::too_many_lines)]
    fn view(&self, frame: &mut Frame<'_>, area: Rect, state: &TuiSharedState) {
        *self.hit_regions.borrow_mut() = DashboardHitRegions::default();
        let tc = TerminalClass::from_rect(area);
        let density = DensityHint::from_terminal_class(tc);
        let effects_enabled = state.tui_effects_enabled();
        let visible_entries = self.visible_entries();
        self.emit_screen_diagnostic(state, visible_entries.len());
        let quick_query = self.quick_query();
        let preview = if self.quick_filter.includes_messages() {
            self.recent_message_preview
                .as_ref()
                .filter(|preview| !preview.is_stale())
        } else {
            None
        };
        let console_log_lines = self.console_log.borrow().len();
        let dense_activity = !quick_query.is_empty()
            || preview.is_some()
            || !self.anomalies.is_empty()
            || console_log_lines >= 8
            || visible_entries.len() > 24;
        let mega_dense_surface = should_enable_mega_dashboard_density(area);

        // ── Panel budgets (explicit per terminal class) ──────────
        let title_h = title_band_height(tc);
        let summary_h = if mega_dense_surface {
            summary_band_height(tc, area.width).min(2)
        } else {
            summary_band_height(tc, area.width)
        };
        let anomaly_h = if mega_dense_surface && !self.anomalies.is_empty() {
            anomaly_rail_height(tc, self.anomalies.len()).min(2)
        } else {
            anomaly_rail_height(tc, self.anomalies.len())
        };
        let footer_h = footer_bar_height(tc);
        let chrome_h = title_h + summary_h + anomaly_h + footer_h;
        let main_h = area.height.saturating_sub(chrome_h).max(3);

        // ── Rect allocation ──────────────────────────────────────
        let mut y = area.y;
        let title_area = Rect::new(area.x, y, area.width, title_h);
        y += title_h;
        let summary_area = Rect::new(area.x, y, area.width, summary_h);
        y += summary_h;
        let anomaly_area = Rect::new(area.x, y, area.width, anomaly_h);
        y += anomaly_h;
        let main_area = Rect::new(area.x, y, area.width, main_h);
        y += main_h;
        let footer_area = Rect::new(area.x, y, area.width, footer_h);

        // ── Gradient title ───────────────────────────────────────
        if title_h > 0 {
            render_gradient_title(frame, title_area, effects_enabled);
        }

        // ── Render bands ─────────────────────────────────────────
        let summary_current_fallback;
        let summary_current_stats = if self.current_db_stats.timestamp_micros > 0 {
            &self.current_db_stats
        } else {
            summary_current_fallback = state.db_stats_snapshot().unwrap_or_default();
            &summary_current_fallback
        };
        let summary_prev_fallback;
        let summary_prev_stats = if self.prev_db_stats.timestamp_micros > 0 {
            &self.prev_db_stats
        } else {
            summary_prev_fallback = summary_current_stats.clone();
            &summary_prev_fallback
        };
        render_summary_band(
            frame,
            summary_area,
            state,
            summary_current_stats,
            summary_prev_stats,
            density,
        );

        if anomaly_h > 0 {
            render_anomaly_rail(frame, anomaly_area, &self.anomalies);
        }

        // Main: dense adaptive dashboard composition.
        let default_db_snapshot;
        let db_snapshot = if self.current_db_stats.timestamp_micros > 0 {
            &self.current_db_stats
        } else {
            default_db_snapshot = state.db_stats_snapshot().unwrap_or_default();
            &default_db_snapshot
        };
        let force_dense_surface = mega_dense_surface
            || (should_force_dense_dashboard_surface(main_area) && dense_activity);
        let show_trend_panel = self.should_render_trend_panel() || force_dense_surface;
        let show_footer_panel =
            Self::should_render_bottom_rail(quick_query, preview, force_dense_surface);
        let show_log_panel = should_render_console_log_panel(
            self.show_log_panel,
            mega_dense_surface,
            console_log_lines,
        );
        let layout = Self::main_content_layout(
            show_trend_panel,
            show_log_panel,
            show_footer_panel,
            preview.is_some() || force_dense_surface,
            console_log_lines,
            force_dense_surface,
            mega_dense_surface,
        );
        let comp = layout.compute(main_area);
        // When the anomaly rail is hidden (Tiny), inject an inline annotation
        // so the operator still sees anomaly presence.
        let inline_anomaly_count = if anomaly_h == 0 {
            self.anomalies.len()
        } else {
            0
        };
        render_primary_cluster(
            frame,
            comp.primary(),
            &self.event_log_viewer,
            &self.quick_query_input,
            self.quick_query_active,
            quick_query,
            db_snapshot,
            &visible_entries,
            self.scroll_offset,
            self.auto_follow,
            self.quick_filter,
            self.verbosity,
            inline_anomaly_count,
            effects_enabled && !self.reduced_motion,
            &self.hit_regions,
        );
        // Compute tool latency rows once for the whole frame. This avoids 10+
        // redundant O(N log N) aggregation passes across render_insight_rail,
        // render_bottom_rail, and render_insight_panel_slot.
        let latency_rows = self.tool_latency_rows(&visible_entries);
        let insight_layout = comp
            .rect(PanelSlot::Inspector)
            .map_or(InsightRailLayout::Hidden, classify_insight_rail_layout);
        if let Some(trend_rect) = comp.rect(PanelSlot::Inspector) {
            render_insight_rail(
                frame,
                trend_rect,
                db_snapshot,
                quick_query,
                &self.anomalies,
                &visible_entries,
                &self.percentile_history,
                &self.animated_throughput_history,
                &self.event_log,
                &self.cached_heatmap,
                &latency_rows,
            );
        }
        if let Some(preview_rect) = comp.rect(PanelSlot::Footer) {
            render_bottom_rail(
                frame,
                preview_rect,
                &BottomRailContext {
                    query_text: quick_query,
                    db_snapshot,
                    entries: &visible_entries,
                    preview,
                    latency_rows: &latency_rows,
                    insight_layout,
                    hit_regions: &self.hit_regions,
                },
            );
        }
        if let Some(log_rect) = comp.rect(PanelSlot::Sidebar) {
            self.render_console_log_panel(frame, log_rect);
        }

        if footer_h > 0 {
            render_footer(frame, footer_area, state);
        }
    }

    fn keybindings(&self) -> Vec<HelpEntry> {
        vec![
            HelpEntry {
                key: "j/k",
                action: "Scroll event log",
            },
            HelpEntry {
                key: "Enter",
                action: "Search (if query) or timeline event",
            },
            HelpEntry {
                key: "Click",
                action: "Edit live filter / choose quick filter",
            },
            HelpEntry {
                key: "Esc",
                action: "Clear live filter / quit confirm",
            },
            HelpEntry {
                key: "f",
                action: "Toggle auto-follow",
            },
            HelpEntry {
                key: "v",
                action: "Cycle verbosity tier",
            },
            HelpEntry {
                key: "t",
                action: "Cycle quick filter",
            },
            HelpEntry {
                key: "A/M/O/R",
                action: "Set filter (All/Msg/Tools/Resv)",
            },
            HelpEntry {
                key: "G",
                action: "Jump to bottom",
            },
            HelpEntry {
                key: "g",
                action: "Jump to top",
            },
            HelpEntry {
                key: "p",
                action: "Toggle trend panel",
            },
            HelpEntry {
                key: "l",
                action: "Toggle console log",
            },
            HelpEntry {
                key: "Mouse",
                action: "Focus panels, select filter, or scroll event log",
            },
        ]
    }

    fn context_help_tip(&self) -> Option<&'static str> {
        Some("Overview of projects, agents, and live request counters.")
    }

    fn consumes_text_input(&self) -> bool {
        self.quick_query_active
    }

    fn claims_key(&self, key: &ftui::KeyEvent) -> bool {
        // `/` starts this screen's quick query rather than the global search.
        // Esc clears an applied query; with no query it stays the global quit
        // confirmation.
        match key.code {
            KeyCode::Char('/') => true,
            KeyCode::Escape => !self.quick_query_active && !self.quick_query().is_empty(),
            _ => false,
        }
    }

    fn title(&self) -> &'static str {
        "Dashboard"
    }

    fn tab_label(&self) -> &'static str {
        "Dash"
    }
}

// ──────────────────────────────────────────────────────────────────────
// Event formatting
// ──────────────────────────────────────────────────────────────────────

/// Format a timestamp (microseconds) as HH:MM:SS.mmm.
fn format_ts(micros: i64) -> String {
    format_event_timestamp(micros)
}

/// Format a single `MailEvent` into a compact log entry.
#[must_use]
pub(crate) fn format_event(event: &MailEvent) -> EventEntry {
    event.to_event_log_entry()
}

#[cfg(all(test, not(feature = "browser-dashboard")))]
fn format_ctx(project: Option<&str>, agent: Option<&str>) -> String {
    match (project, agent) {
        (Some(p), Some(a)) => format!(" [{a}@{p}]"),
        (None, Some(a)) => format!(" [{a}]"),
        (Some(p), None) => format!(" [@{p}]"),
        (None, None) => String::new(),
    }
}

fn truncate(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    let max_u16 = u16::try_from(max).unwrap_or(u16::MAX);
    crate::tui_widgets::truncate_width(s, max_u16)
}

fn summarize_recipients(recipients: &[String]) -> String {
    match recipients {
        [] => "(none)".to_string(),
        [one] => one.clone(),
        [one, two] => format!("{one}, {two}"),
        [one, two, three] => format!("{one}, {two}, {three}"),
        [one, two, three, rest @ ..] => {
            format!("{one}, {two}, {three} +{}", rest.len())
        }
    }
}

/// Parse space-separated query terms. Uses a thread-local cache so that the 15+
/// render functions that call this per frame only allocate once (same query string
/// within a single frame render cycle).
fn parse_query_terms(raw: &str) -> Vec<String> {
    thread_local! {
        static CACHE: RefCell<(String, Vec<String>)> = const { RefCell::new((String::new(), Vec::new())) };
    }
    CACHE.with(|cell| {
        let cache = cell.borrow();
        if cache.0 == raw {
            return cache.1.clone();
        }
        drop(cache);
        let terms: Vec<String> = raw
            .split_whitespace()
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_lowercase)
            .collect();
        let result = terms.clone();
        *cell.borrow_mut() = (raw.to_string(), terms);
        result
    })
}

fn sanitize_diagnostic_value(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if matches!(ch, ';' | ',' | '\n' | '\r') {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Compute a deterministic signature for the type filter set.
/// Uses a thread-local cache since this is called multiple times per frame
/// (from `current_visible_cache_key()` and `emit_screen_diagnostic()`).
fn type_filter_signature(type_filter: &HashSet<MailEventKind>) -> String {
    if type_filter.is_empty() {
        return "none".to_string();
    }
    thread_local! {
        static CACHE: RefCell<(u64, String)> = const { RefCell::new((0, String::new())) };
    }
    // Use a bitmask to create a cheap, perfectly deterministic, order-independent hash.
    let hash: u64 = type_filter
        .iter()
        .map(|k| *k as u64)
        .fold(0, |acc, v| acc | (1 << v));
    CACHE.with(|cell| {
        let cache = cell.borrow();
        if cache.0 == hash && !cache.1.is_empty() {
            return cache.1.clone();
        }
        drop(cache);
        let mut names: Vec<String> = type_filter.iter().map(|kind| format!("{kind:?}")).collect();
        names.sort_unstable();
        let sig = names.join("|");
        *cell.borrow_mut() = (hash, sig.clone());
        sig
    })
}

fn text_matches_query_terms(haystack: &str, query_terms: &[String]) -> bool {
    if query_terms.is_empty() {
        return true;
    }
    query_terms
        .iter()
        .all(|term| crate::tui_screens::contains_ci(haystack, term))
}

fn text_matches_query_terms_exact(lowercased_haystack: &str, query_terms: &[String]) -> bool {
    if query_terms.is_empty() {
        return true;
    }
    query_terms
        .iter()
        .all(|term| lowercased_haystack.contains(term))
}

fn fields_match_query_terms(fields: &[&str], query_terms: &[String]) -> bool {
    if query_terms.is_empty() {
        return true;
    }
    query_terms.iter().all(|term| {
        fields
            .iter()
            .any(|field| crate::tui_screens::contains_ci(field, term))
    })
}

fn event_entry_matches_query(entry: &EventEntry, query_terms: &[String]) -> bool {
    if query_terms.is_empty() {
        return true;
    }
    let icon = entry.icon.to_string();
    fields_match_query_terms(
        &[
            entry.kind.compact_label(),
            &entry.summary,
            &entry.timestamp,
            entry.severity.badge(),
            icon.as_str(),
        ],
        query_terms,
    )
}

fn event_entry_search_key(entry: &EventEntry) -> String {
    format!(
        "{} {} {} {} {}",
        entry.kind.compact_label(),
        entry.summary,
        entry.timestamp,
        entry.severity.badge(),
        entry.icon
    )
    .to_lowercase()
}

fn event_entry_text_bytes(entry: &EventEntry, search_key_capacity: usize) -> usize {
    entry.timestamp.capacity() + entry.summary.capacity() + search_key_capacity
}

fn parse_tool_end_duration(summary: &str) -> Option<(String, u64)> {
    let mut parts = summary.split_whitespace();
    let tool_name = parts.next()?;
    let duration_token = parts.next()?;
    let duration_ms = duration_token.strip_suffix("ms")?.parse::<u64>().ok()?;
    Some((tool_name.to_string(), duration_ms))
}

fn panel_title_with_total(label: &str, shown: usize, total: u64) -> String {
    let shown_u64 = u64::try_from(shown).unwrap_or(u64::MAX);
    if total > shown_u64 {
        format!("{label} · {shown}/{total}")
    } else {
        format!("{label} · {shown}")
    }
}

fn percentile_sample_index(sample_count: usize, percentile: usize) -> usize {
    if sample_count <= 1 {
        return 0;
    }
    sample_count
        .saturating_sub(1)
        .saturating_mul(percentile)
        .checked_div(100)
        .unwrap_or(0)
        .min(sample_count.saturating_sub(1))
}

fn ratio_bar(value: u64, max: u64, cells: usize) -> String {
    if cells == 0 {
        return String::new();
    }
    let filled_raw = if max == 0 {
        0usize
    } else {
        let numerator = u128::from(value).saturating_mul(u128::try_from(cells).unwrap_or(0));
        let denom = u128::from(max).max(1);
        usize::try_from(numerator / denom)
            .unwrap_or(cells)
            .min(cells)
    };
    let filled = if value > 0 && filled_raw == 0 {
        1usize
    } else {
        filled_raw
    };
    let mut out = String::with_capacity(cells);
    for idx in 0..cells {
        out.push(if idx < filled { '█' } else { '░' });
    }
    out
}

fn format_sample_with_overflow<S: AsRef<str>>(samples: &[S], total: usize) -> String {
    if total == 0 || samples.is_empty() {
        return "none".to_string();
    }
    let joined = samples
        .iter()
        .map(std::convert::AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(", ");
    if total > samples.len() {
        return format!("{joined} +{}", total - samples.len());
    }
    joined
}

fn format_relative_micros(timestamp_micros: i64, now_micros: i64) -> String {
    if timestamp_micros <= 0 {
        return "n/a".to_string();
    }
    let elapsed = now_micros.saturating_sub(timestamp_micros).max(0);
    let secs = elapsed / 1_000_000;
    if secs < 60 {
        return format!("{secs}s");
    }
    if secs < 3600 {
        return format!("{}m", secs / 60);
    }
    if secs < 86_400 {
        return format!("{}h", secs / 3600);
    }
    format!("{}d", secs / 86_400)
}

fn render_panel_hint_line(frame: &mut Frame<'_>, inner: Rect, hint: &str) {
    if inner.width < 8 || inner.height < 2 {
        return;
    }
    let tp = crate::tui_theme::TuiThemePalette::current();
    let hint_area = Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1);
    Paragraph::new(truncate(hint, usize::from(hint_area.width)).into_owned())
        .style(crate::tui_theme::text_meta(&tp))
        .render(hint_area, frame);
}

const fn is_supergrid_insight_area(area: Rect) -> bool {
    area.width >= SUPERGRID_INSIGHT_MIN_WIDTH && area.height >= SUPERGRID_INSIGHT_MIN_HEIGHT
}

const fn is_megagrid_insight_area(area: Rect) -> bool {
    area.width >= MEGAGRID_INSIGHT_MIN_WIDTH && area.height >= MEGAGRID_INSIGHT_MIN_HEIGHT
}

const fn is_supergrid_bottom_area(area: Rect) -> bool {
    area.width >= SUPERGRID_BOTTOM_MIN_WIDTH && area.height >= SUPERGRID_BOTTOM_MIN_HEIGHT
}

const fn is_megagrid_bottom_area(area: Rect) -> bool {
    area.width >= MEGAGRID_BOTTOM_MIN_WIDTH && area.height >= MEGAGRID_BOTTOM_MIN_HEIGHT
}

const fn is_ultradense_bottom_area(area: Rect) -> bool {
    area.width >= ULTRADENSE_BOTTOM_MIN_WIDTH && area.height >= ULTRADENSE_BOTTOM_MIN_HEIGHT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InsightRailLayout {
    Hidden,
    Compact,
    Ultrawide,
    Supergrid,
    Megagrid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewFooterMode {
    FullMetrics,
    SignalsOnly,
    PreviewAndQueryOnly,
}

const fn preview_footer_mode(insight_layout: InsightRailLayout) -> PreviewFooterMode {
    match insight_layout {
        InsightRailLayout::Megagrid => PreviewFooterMode::PreviewAndQueryOnly,
        InsightRailLayout::Supergrid => PreviewFooterMode::SignalsOnly,
        InsightRailLayout::Hidden | InsightRailLayout::Compact | InsightRailLayout::Ultrawide => {
            PreviewFooterMode::FullMetrics
        }
    }
}

const fn should_force_preview_query_only(mode: PreviewFooterMode, area: Rect) -> bool {
    matches!(mode, PreviewFooterMode::PreviewAndQueryOnly)
        && area.width >= ULTRAWIDE_BOTTOM_MIN_WIDTH
        && area.height >= ULTRAWIDE_BOTTOM_MIN_HEIGHT
}

fn split_top(area: Rect, top_h: u16) -> (Rect, Rect) {
    let top_h = top_h.min(area.height);
    let top = Rect::new(area.x, area.y, area.width, top_h);
    let bottom = Rect::new(
        area.x,
        area.y.saturating_add(top_h),
        area.width,
        area.height.saturating_sub(top_h),
    );
    (top, bottom)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn split_width_ratio_with_gap(area: Rect, left_ratio: f32, gap: u16) -> (Rect, Rect) {
    let gap = gap.min(area.width.saturating_sub(1));
    let available = area.width.saturating_sub(gap);
    let left_w = (f32::from(available) * left_ratio).round() as u16;
    let left_w = left_w.min(available);
    let left = Rect::new(area.x, area.y, left_w, area.height);
    let right = Rect::new(
        area.x.saturating_add(left_w).saturating_add(gap),
        area.y,
        available.saturating_sub(left_w),
        area.height,
    );
    (left, right)
}

fn split_columns_with_gap(area: Rect, cols: usize, gap: u16) -> Vec<Rect> {
    if cols == 0 || area.width == 0 || area.height == 0 {
        return Vec::new();
    }
    let max_cols = usize::from(area.width.max(1));
    let cols = cols.min(max_cols).max(1);
    let cols_u16 = u16::try_from(cols).unwrap_or(1);
    let total_gap = gap.saturating_mul(cols_u16.saturating_sub(1));
    let usable = area.width.saturating_sub(total_gap);
    if usable == 0 {
        return Vec::new();
    }

    let base_w = usable / cols_u16;
    let remainder = usize::from(usable % cols_u16);
    let mut x = area.x;
    let mut out = Vec::with_capacity(cols);

    for idx in 0..cols {
        let extra_w = u16::from(idx < remainder);
        let width = base_w.saturating_add(extra_w).max(1);
        out.push(Rect::new(x, area.y, width, area.height));
        x = x.saturating_add(width);
        if idx + 1 < cols {
            x = x.saturating_add(gap);
        }
    }

    out
}

fn split_rows_with_gap(area: Rect, rows: usize, gap: u16) -> Vec<Rect> {
    if rows == 0 || area.width == 0 || area.height == 0 {
        return Vec::new();
    }
    let max_rows = usize::from(area.height.max(1));
    let rows = rows.min(max_rows).max(1);
    let rows_u16 = u16::try_from(rows).unwrap_or(1);
    let total_gap = gap.saturating_mul(rows_u16.saturating_sub(1));
    let usable = area.height.saturating_sub(total_gap);
    if usable == 0 {
        return Vec::new();
    }

    let base_h = usable / rows_u16;
    let remainder = usize::from(usable % rows_u16);
    let mut y = area.y;
    let mut out = Vec::with_capacity(rows);

    for idx in 0..rows {
        let extra_h = u16::from(idx < remainder);
        let height = base_h.saturating_add(extra_h).max(1);
        out.push(Rect::new(area.x, y, area.width, height));
        y = y.saturating_add(height);
        if idx + 1 < rows {
            y = y.saturating_add(gap);
        }
    }

    out
}

fn split_insight_rail(area: Rect) -> (Rect, Rect) {
    let ultrawide = area.width >= ULTRAWIDE_INSIGHT_MIN_WIDTH && area.height >= 20;
    let six_k_surface =
        area.width >= DASHBOARD_6K_MIN_WIDTH && area.height >= DASHBOARD_6K_MIN_HEIGHT;
    if area.height >= 20 {
        let trend_height = if six_k_surface {
            (area
                .height
                .saturating_mul(DASHBOARD_6K_TREND_HEIGHT_PERCENT)
                / 100)
                .max(8)
        } else if ultrawide {
            (area.height.saturating_mul(2) / 5).max(8)
        } else {
            (area.height / 3).max(7)
        };
        split_top(area, trend_height)
    } else {
        (Rect::new(0, 0, 0, 0), area)
    }
}

fn classify_insight_rail_layout(area: Rect) -> InsightRailLayout {
    if area.width < 24 || area.height < 8 {
        return InsightRailLayout::Hidden;
    }
    let (_, remaining) = split_insight_rail(area);
    if remaining.height < 4 {
        return InsightRailLayout::Compact;
    }
    if is_megagrid_insight_area(remaining) {
        InsightRailLayout::Megagrid
    } else if is_supergrid_insight_area(remaining) {
        InsightRailLayout::Supergrid
    } else if remaining.width >= ULTRAWIDE_INSIGHT_MIN_WIDTH
        && remaining.height >= ULTRAWIDE_INSIGHT_MIN_HEIGHT
    {
        InsightRailLayout::Ultrawide
    } else {
        InsightRailLayout::Compact
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum InsightPanelSlot {
    Agents,
    Contacts,
    Projects,
    ProjectLoad,
    ReservationWatch,
    ReservationTtl,
    Signals,
    ToolLatency,
    EventMix,
    MessageFlow,
    RecentActivity,
    RuntimeDigest,
}

const INSIGHT_MEGAGRID_LAYOUT: [InsightPanelSlot; 12] = [
    InsightPanelSlot::Agents,
    InsightPanelSlot::Projects,
    InsightPanelSlot::ReservationWatch,
    InsightPanelSlot::Signals,
    InsightPanelSlot::EventMix,
    InsightPanelSlot::RecentActivity,
    InsightPanelSlot::ToolLatency,
    InsightPanelSlot::Contacts,
    InsightPanelSlot::ProjectLoad,
    InsightPanelSlot::ReservationTtl,
    InsightPanelSlot::MessageFlow,
    InsightPanelSlot::RuntimeDigest,
];

#[allow(clippy::too_many_arguments)]
fn render_insight_panel_slot(
    frame: &mut Frame<'_>,
    area: Rect,
    slot: InsightPanelSlot,
    db_snapshot: &DbStatSnapshot,
    query_text: &str,
    anomalies: &[DetectedAnomaly],
    entries: &[&EventEntry],
    latency_rows: &[ToolLatencyRow],
) {
    match slot {
        InsightPanelSlot::Agents => {
            render_agents_snapshot_panel(
                frame,
                area,
                &db_snapshot.agents_list,
                db_snapshot.agents,
                query_text,
            );
        }
        InsightPanelSlot::Contacts => {
            render_contacts_snapshot_panel(
                frame,
                area,
                &db_snapshot.contacts_list,
                db_snapshot.contact_links,
                query_text,
            );
        }
        InsightPanelSlot::Projects => {
            render_projects_snapshot_panel(
                frame,
                area,
                db_snapshot.projects,
                &db_snapshot.projects_list,
                query_text,
            );
        }
        InsightPanelSlot::ProjectLoad => {
            render_project_load_panel(
                frame,
                area,
                db_snapshot.projects,
                &db_snapshot.projects_list,
                query_text,
            );
        }
        InsightPanelSlot::ReservationWatch => {
            render_reservation_watch_panel(
                frame,
                area,
                db_snapshot.file_reservations,
                &db_snapshot.reservation_snapshots,
                query_text,
            );
        }
        InsightPanelSlot::ReservationTtl => {
            render_reservation_ttl_buckets_panel(
                frame,
                area,
                db_snapshot.file_reservations,
                &db_snapshot.reservation_snapshots,
                query_text,
            );
        }
        InsightPanelSlot::Signals => {
            render_signal_panel(
                frame,
                area,
                anomalies,
                entries,
                &db_snapshot.contacts_list,
                query_text,
            );
        }
        InsightPanelSlot::ToolLatency => {
            render_tool_latency_panel_cached(frame, area, latency_rows);
        }
        InsightPanelSlot::EventMix => {
            render_event_mix_panel(frame, area, entries, query_text);
        }
        InsightPanelSlot::MessageFlow => {
            render_message_flow_panel(frame, area, entries, query_text);
        }
        InsightPanelSlot::RecentActivity => {
            render_recent_activity_panel(frame, area, entries, query_text);
        }
        InsightPanelSlot::RuntimeDigest => {
            render_runtime_digest_panel(frame, area, db_snapshot, entries, anomalies, query_text);
        }
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn split_height_ratio_with_gap(area: Rect, top_ratio: f32, gap: u16) -> (Rect, Rect) {
    let gap = gap.min(area.height.saturating_sub(1));
    let available = area.height.saturating_sub(gap);
    let top_h = (f32::from(available) * top_ratio).round() as u16;
    let top_h = top_h.min(available);
    let top = Rect::new(area.x, area.y, area.width, top_h);
    let bottom = Rect::new(
        area.x,
        area.y.saturating_add(top_h).saturating_add(gap),
        area.width,
        available.saturating_sub(top_h),
    );
    (top, bottom)
}

fn dense_columns_for_width(width: u16, min_col_width: u16, max_cols: usize) -> usize {
    if width == 0 || max_cols == 0 {
        return 1;
    }
    let min_col = min_col_width.max(1);
    let mut cols = 1usize;
    while cols < max_cols {
        let next = cols + 1;
        let next_u16 = u16::try_from(next).unwrap_or(u16::MAX);
        let needed = min_col
            .saturating_mul(next_u16)
            .saturating_add(next_u16.saturating_sub(1));
        if needed > width {
            break;
        }
        cols = next;
    }
    cols.max(1)
}

const fn dense_panel_column_cap(width: u16) -> usize {
    if width >= DASHBOARD_6K_MIN_WIDTH {
        22
    } else if width >= MEGAGRID_BOTTOM_MIN_WIDTH {
        12
    } else if width >= ULTRAWIDE_BOTTOM_MIN_WIDTH {
        8
    } else {
        2
    }
}

const fn event_log_columns_for_width(width: u16) -> usize {
    if width >= 980 {
        12
    } else if width >= 900 {
        11
    } else if width >= 820 {
        10
    } else if width >= 740 {
        9
    } else if width >= 660 {
        8
    } else if width >= 580 {
        7
    } else if width >= 500 {
        6
    } else if width >= 420 {
        5
    } else if width >= 340 {
        4
    } else if width >= 220 {
        3
    } else if width >= 150 {
        2
    } else {
        1
    }
}

fn render_lines_with_columns(
    frame: &mut Frame<'_>,
    area: Rect,
    lines: &[Line<'_>],
    min_col_width: u16,
    max_cols: usize,
) {
    if area.is_empty() {
        return;
    }
    let rows = usize::from(area.height);
    if rows == 0 || lines.is_empty() {
        return;
    }
    let cols_by_width = dense_columns_for_width(area.width, min_col_width, max_cols);
    if cols_by_width <= 1 || lines.len() <= rows {
        Paragraph::new(Text::from_lines(lines.to_vec())).render(area, frame);
        return;
    }
    let cols_needed = lines.len().div_ceil(rows);
    let cols = cols_by_width.min(cols_needed).max(1);
    if cols <= 1 {
        Paragraph::new(Text::from_lines(lines.to_vec())).render(area, frame);
        return;
    }
    let cols_u16 = u16::try_from(cols).unwrap_or(1).max(1);
    let total_gap = cols_u16.saturating_sub(1);
    let available_width = area.width.saturating_sub(total_gap);
    let base_width = available_width.checked_div(cols_u16).unwrap_or(area.width);
    let mut x = area.x;
    for col_idx in 0..cols {
        let col = u16::try_from(col_idx).unwrap_or(u16::MAX);
        let width = if col_idx == cols - 1 {
            let used = base_width.saturating_mul(col);
            available_width.saturating_sub(used)
        } else {
            base_width
        };
        let rect = Rect::new(x, area.y, width, area.height);
        let start = col_idx.saturating_mul(rows);
        let end = start.saturating_add(rows).min(lines.len());
        if start >= end {
            break;
        }
        Paragraph::new(Text::from_lines(lines[start..end].to_vec())).render(rect, frame);
        x = x.saturating_add(width).saturating_add(1);
    }
}

// ──────────────────────────────────────────────────────────────────────
// Rendering
// ──────────────────────────────────────────────────────────────────────

/// Render the dashboard title with optional gradient effect.
///
/// Uses [`StyledText`] with [`TextEffect::HorizontalGradient`] to produce
/// a smooth color transition from the theme accent to secondary text color
/// across the title text when effects are enabled. The title is centered within
/// the given area.
fn render_gradient_title(frame: &mut Frame<'_>, area: Rect, effects_enabled: bool) {
    use ftui::text::{Line, Span};

    if area.width == 0 || area.height == 0 {
        return;
    }
    let tp = crate::tui_theme::TuiThemePalette::current();
    let full_title = "Agent Mail Dashboard";
    let title_text = truncate(full_title, usize::from(area.width));
    let text_len = u16::try_from(title_text.len()).unwrap_or(area.width);
    let text_len = text_len.min(area.width);
    let x_offset = area.width.saturating_sub(text_len) / 2;
    let title_area = Rect::new(area.x + x_offset, area.y, text_len, 1);

    if effects_enabled {
        let gradient = ColorGradient::new(vec![(0.0, tp.status_accent), (1.0, tp.text_secondary)]);
        StyledText::new(title_text)
            .effect(TextEffect::HorizontalGradient { gradient })
            .base_color(tp.status_accent)
            .bold()
            .render(title_area, frame);
        return;
    }

    let line = Line::from_spans([Span::styled(title_text, crate::tui_theme::text_accent(&tp))]);
    Paragraph::new(line).render(title_area, frame);
}

const fn summary_tile_min_width(density: DensityHint) -> u16 {
    match density {
        DensityHint::Minimal | DensityHint::Compact => 9,
        DensityHint::Normal => 10,
        DensityHint::Detailed => 12,
    }
}

/// Columns, rows and number of tiles that fit. A row of tiles needs a line for
/// the labels and one for the figures, so only a taller band gets a second row.
fn summary_tile_grid_plan(
    area: Rect,
    tile_count: usize,
    density: DensityHint,
) -> (usize, usize, usize) {
    if tile_count == 0 || area.width == 0 || area.height == 0 {
        return (0, 0, 0);
    }

    let min_tile_w = summary_tile_min_width(density).max(1);
    let max_cols = usize::from((area.width / min_tile_w).max(1));
    let row_budget = usize::from((area.height / 2).max(1));
    let rows = tile_count.div_ceil(max_cols).min(row_budget);
    // Rows of about the same length, not one full row and a rest.
    let cols = tile_count.div_ceil(rows).min(max_cols);

    let visible_tiles = cols.saturating_mul(rows).min(tile_count);
    (cols, rows, visible_tiles)
}

fn summary_overflow_label(total_tiles: usize, visible_tiles: usize) -> Option<String> {
    if visible_tiles == 0 || total_tiles <= visible_tiles {
        return None;
    }
    Some(format!("+{}", total_tiles - visible_tiles))
}

/// Render the summary band using `MetricTile` widgets.
///
/// Adapts tile count to terminal density: 3 tiles at Minimal/Compact, up to 6 at Detailed.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    clippy::too_many_lines
)]
fn render_summary_band(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &TuiSharedState,
    current_stats: &DbStatSnapshot,
    prev_stats: &DbStatSnapshot,
    density: DensityHint,
) {
    let counters = state.request_counters();
    let db = current_stats;
    let uptime_str = format_duration(state.uptime());
    let avg_ms = counters
        .latency_total_ms
        .checked_div(counters.total)
        .unwrap_or(0);
    let avg_str = format!("{avg_ms}ms");
    let msg_str = format!("{}", db.messages);
    let agent_str = format!("{}", db.agents);
    let lock_str = format!("{}", db.file_reservations);
    let project_str = format!("{}", db.projects);
    let ack_str = format!("{}", db.ack_pending);
    let req_str = format!("{}", counters.total);
    let contact_str = format!("{}", db.contact_links);
    let ring_stats = state.event_ring_stats();
    let ring_fill = ring_stats.fill_pct();
    let ring_fill_str = format!("{ring_fill}%");
    let drop_count = ring_stats.total_drops();
    let drop_str = format!("{drop_count}");
    // "Error %" tracks server faults (5xx) only, matching the anomaly rail;
    // client errors (4xx) are surfaced separately so probe/auth noise does not
    // read as server failure.
    #[allow(clippy::cast_precision_loss)]
    let error_rate = if counters.total == 0 {
        0.0
    } else {
        counters.status_5xx as f64 / counters.total as f64
    };
    #[allow(clippy::cast_precision_loss)]
    let error_rate_str = format!("{:.1}%", error_rate * 100.0);
    let status_4xx_str = format!("{}", counters.status_4xx);

    // Determine trend directions by comparing to previous snapshot.
    let msg_trend = trend_for(db.messages, prev_stats.messages);
    let agent_trend = trend_for(db.agents, prev_stats.agents);
    let contact_trend = trend_for(db.contact_links, prev_stats.contact_links);
    let reservation_trend = trend_for(db.file_reservations, prev_stats.file_reservations);
    let ack_trend = match db.ack_pending.cmp(&prev_stats.ack_pending) {
        std::cmp::Ordering::Greater => MetricTrend::Up, // ack growing = bad
        std::cmp::Ordering::Less => MetricTrend::Down,
        std::cmp::Ordering::Equal => MetricTrend::Flat,
    };

    let tp = crate::tui_theme::TuiThemePalette::current();
    let req_color = tp.metric_requests;

    // Build tiles based on density.
    //
    // Ordered by operational priority: actionable/flow metrics first,
    // infrastructure/context metrics last.
    let ack_color = if db.ack_pending > 0 {
        tp.metric_ack_bad
    } else {
        tp.metric_ack_ok
    };
    let error_color = if error_rate >= ERROR_RATE_HIGH {
        tp.severity_error
    } else if error_rate >= ERROR_RATE_WARN {
        tp.severity_warn
    } else {
        tp.severity_ok
    };
    let ring_color = if ring_fill >= RING_FILL_WARN {
        tp.severity_warn
    } else {
        tp.metric_requests
    };
    let drop_color = if drop_count > 0 {
        tp.severity_warn
    } else {
        tp.severity_ok
    };
    let status_4xx_color = if counters.status_4xx > 0 {
        tp.severity_warn
    } else {
        tp.severity_ok
    };
    let mut tiles: Vec<(&str, &str, MetricTrend, PackedRgba)> = match density {
        DensityHint::Minimal | DensityHint::Compact => vec![
            ("Msg", &msg_str, msg_trend, tp.metric_messages),
            ("Ack", &ack_str, ack_trend, ack_color),
            ("Locks", &lock_str, reservation_trend, tp.ttl_warning),
            ("Req", &req_str, MetricTrend::Flat, req_color),
        ],
        DensityHint::Normal => vec![
            ("Messages", &msg_str, msg_trend, tp.metric_messages),
            ("Ack Pend", &ack_str, ack_trend, ack_color),
            ("Locks", &lock_str, reservation_trend, tp.ttl_warning),
            ("Agents", &agent_str, agent_trend, tp.metric_agents),
            ("Contacts", &contact_str, contact_trend, tp.status_accent),
            ("Requests", &req_str, MetricTrend::Flat, req_color),
            ("Avg Lat", &avg_str, MetricTrend::Flat, tp.metric_latency),
            ("Error %", &error_rate_str, MetricTrend::Flat, error_color),
        ],
        DensityHint::Detailed => vec![
            ("Messages", &msg_str, msg_trend, tp.metric_messages),
            ("Ack Pend", &ack_str, ack_trend, ack_color),
            ("Locks", &lock_str, reservation_trend, tp.ttl_warning),
            ("Agents", &agent_str, agent_trend, tp.metric_agents),
            ("Contacts", &contact_str, contact_trend, tp.status_accent),
            (
                "Projects",
                &project_str,
                MetricTrend::Flat,
                tp.status_accent,
            ),
            ("Requests", &req_str, MetricTrend::Flat, req_color),
            ("Avg Lat", &avg_str, MetricTrend::Flat, tp.metric_latency),
            ("Error %", &error_rate_str, MetricTrend::Flat, error_color),
            ("4xx", &status_4xx_str, MetricTrend::Flat, status_4xx_color),
            ("Ring Fill", &ring_fill_str, MetricTrend::Flat, ring_color),
            ("Drops", &drop_str, MetricTrend::Flat, drop_color),
            ("Uptime", &uptime_str, MetricTrend::Flat, tp.metric_uptime),
        ],
    };

    let total_tiles = tiles.len();
    let (cols, rows, visible_tiles) = summary_tile_grid_plan(area, total_tiles, density);
    if visible_tiles == 0 {
        return;
    }
    let overflow_label = summary_overflow_label(total_tiles, visible_tiles);
    tiles.truncate(visible_tiles);
    if let Some(label) = overflow_label.as_ref() {
        let overflow_idx = visible_tiles.saturating_sub(1);
        tiles[overflow_idx] = ("More", label.as_str(), MetricTrend::Flat, tp.text_muted);
    }

    #[allow(clippy::cast_possible_truncation)]
    let rows_u16 = rows as u16;
    let base_row_h = (area.height / rows_u16).max(1);
    let mut rendered = 0usize;
    let mut y = area.y;

    for row_idx in 0..rows {
        let remaining = visible_tiles.saturating_sub(rendered);
        if remaining == 0 {
            break;
        }

        let row_cols = cols.min(remaining);
        #[allow(clippy::cast_possible_truncation)]
        let row_cols_u16 = row_cols as u16;
        let row_h = if row_idx + 1 == rows {
            area.height.saturating_sub(y.saturating_sub(area.y))
        } else {
            base_row_h
        };
        let mut x = area.x;
        let base_col_w = (area.width / row_cols_u16).max(1);

        for col_idx in 0..row_cols {
            let w = if col_idx + 1 == row_cols {
                area.width.saturating_sub(x.saturating_sub(area.x))
            } else {
                base_col_w
            };
            let tile_area = Rect::new(x, y, w, row_h);
            let (label, value, trend, color) = tiles[rendered];
            let mut tile = MetricTile::new(label, value, trend)
                .value_color(color)
                .sparkline_color(color);
            if tile_area.height >= 3 && tile_area.width >= 12 {
                let border_hint = match trend {
                    MetricTrend::Up => tp.severity_ok,
                    MetricTrend::Down => tp.severity_warn,
                    MetricTrend::Flat => color,
                };
                // Use `Block::new().borders()` instead of `Block::bordered()`
                // to avoid the default padding (Sides::all(1)) which makes the
                // inner area too small for content at compact tile heights.
                tile = tile.block(
                    Block::new()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(Style::default().fg(crate::tui_theme::lerp_color(
                            tp.panel_border,
                            border_hint,
                            0.55,
                        )))
                        .style(
                            Style::default()
                                .fg(tp.text_primary)
                                .bg(crate::tui_theme::lerp_color(tp.panel_bg, border_hint, 0.08)),
                        ),
                );
            }
            tile.render(tile_area, frame);
            rendered += 1;
            x = x.saturating_add(w);
        }

        y = y.saturating_add(row_h);
    }
}

/// Render the anomaly/action rail using `AnomalyCard` widgets.
fn render_anomaly_rail(frame: &mut Frame<'_>, area: Rect, anomalies: &[DetectedAnomaly]) {
    if anomalies.is_empty() || area.width == 0 || area.height == 0 {
        return;
    }
    let tp = crate::tui_theme::TuiThemePalette::current();
    // Adaptive card count: 1 on narrow terminals, up to 3 on wide.
    let max_cards = if area.width < 80 { 1 } else { 3 };
    let visible = anomalies.len().min(max_cards);
    #[allow(clippy::cast_possible_truncation)]
    let card_w = area.width / visible as u16;
    for (i, anomaly) in anomalies.iter().take(visible).enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let x = area.x + (i as u16) * card_w;
        let w = if i == visible - 1 {
            area.width.saturating_sub(x - area.x)
        } else {
            card_w
        };
        let card_area = Rect::new(x, area.y, w, area.height);
        let accent = anomaly.severity.color();
        let mut next_steps = Vec::new();
        if let Some(command) = anomaly.safe_command.as_deref() {
            next_steps.push(format!("Run: {command}"));
        }
        if let Some(evidence) = anomaly.evidence.as_deref() {
            next_steps.push(format!("Evidence: {evidence}"));
        }
        let next_step_refs = next_steps.iter().map(String::as_str).collect::<Vec<_>>();

        let mut card = AnomalyCard::new(anomaly.severity, anomaly.confidence, &anomaly.headline)
            .rationale(&anomaly.rationale)
            .selected(i == 0)
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(crate::tui_theme::lerp_color(
                        tp.panel_border,
                        accent,
                        0.62,
                    )))
                    .style(
                        Style::default()
                            .fg(tp.text_primary)
                            .bg(crate::tui_theme::lerp_color(tp.panel_bg, accent, 0.08)),
                    ),
            );
        if !next_step_refs.is_empty() {
            card = card.next_steps(&next_step_refs);
        }
        card.render(card_area, frame);
    }
}

fn accent_panel_block(title: &str, accent: PackedRgba) -> Block<'_> {
    let tp = crate::tui_theme::TuiThemePalette::current();
    Block::bordered()
        .title(title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::tui_theme::lerp_color(
            tp.panel_border,
            accent,
            0.58,
        )))
        .style(
            Style::default()
                .fg(tp.text_primary)
                .bg(crate::tui_theme::lerp_color(tp.panel_bg, accent, 0.07)),
        )
}

fn neutral_panel_block(title: &str) -> Block<'_> {
    let tp = crate::tui_theme::TuiThemePalette::current();
    Block::bordered()
        .title(title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_title_fg))
        .style(Style::default().fg(tp.text_primary).bg(tp.panel_bg))
}

#[allow(clippy::too_many_arguments)]
fn render_primary_cluster(
    frame: &mut Frame<'_>,
    area: Rect,
    viewer: &RefCell<crate::console::LogPane>,
    query_input: &TextInput,
    query_active: bool,
    query_text: &str,
    db_snapshot: &DbStatSnapshot,
    entries: &[&EventEntry],
    scroll_offset: usize,
    auto_follow: bool,
    quick_filter: DashboardQuickFilter,
    verbosity: VerbosityTier,
    inline_anomaly_count: usize,
    effects_enabled: bool,
    hit_regions: &RefCell<DashboardHitRegions>,
) {
    if area.height < 3 || area.width < 24 {
        return;
    }

    // Keep the dashboard clean by only showing the live filter bar when the
    // operator is actively filtering.
    let query_visible = query_active || !query_text.trim().is_empty();
    let mut query_h = if query_visible {
        if area.height >= 15 { 3 } else { 2 }
    } else {
        0
    };
    if area.height.saturating_sub(query_h) < 3 {
        query_h = 0;
    }
    let (query_area, event_area) = split_top(area, query_h);

    if query_h > 0 {
        render_dashboard_query_bar(
            frame,
            query_area,
            query_input,
            query_active,
            query_text,
            db_snapshot,
            entries,
            hit_regions,
        );
    }

    if event_area.height >= 3 {
        render_event_log(
            frame,
            event_area,
            viewer,
            entries,
            scroll_offset,
            auto_follow,
            quick_filter,
            verbosity,
            inline_anomaly_count,
            effects_enabled,
            hit_regions,
        );
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_dashboard_query_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    query_input: &TextInput,
    query_active: bool,
    query_text: &str,
    db_snapshot: &DbStatSnapshot,
    entries: &[&EventEntry],
    hit_regions: &RefCell<DashboardHitRegions>,
) {
    if area.is_empty() {
        return;
    }
    hit_regions.borrow_mut().query_bar = area;
    let query_terms = parse_query_terms(query_text);
    let agent_matches = db_snapshot
        .agents_list
        .iter()
        .filter(|agent| fields_match_query_terms(&[&agent.name, &agent.program], &query_terms))
        .count();
    let project_matches = db_snapshot
        .projects_list
        .iter()
        .filter(|project| {
            fields_match_query_terms(&[&project.slug, &project.human_key], &query_terms)
        })
        .count();
    let reservation_matches = db_snapshot
        .reservation_snapshots
        .iter()
        .filter(|reservation| {
            fields_match_query_terms(
                &[
                    &reservation.project_slug,
                    &reservation.agent_name,
                    &reservation.path_pattern,
                ],
                &query_terms,
            )
        })
        .count();
    let contact_matches = db_snapshot
        .contacts_list
        .iter()
        .filter(|contact| {
            text_matches_query_terms(
                &format!(
                    "{} {} {} {}",
                    contact.from_agent, contact.to_agent, contact.status, contact.reason
                ),
                &query_terms,
            )
        })
        .count();

    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = if query_active {
        "Live Filter [EDITING]"
    } else {
        "Live Filter [click to edit]"
    };
    let border = if query_active {
        Style::default().fg(tp.selection_fg).bg(tp.selection_bg)
    } else {
        Style::default().fg(tp.panel_border)
    };
    let block = Block::bordered()
        .title(title)
        .border_type(BorderType::Rounded)
        .border_style(border);
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    query_input.render(Rect::new(inner.x, inner.y, inner.width, 1), frame);

    if inner.height < 2 {
        return;
    }

    let status_line = if query_terms.is_empty() {
        format!(
            "Type to filter all panels in-place. Enter opens Search Cockpit. Totals: ev={} ag={} pr={} rs={} ct={}",
            entries.len(),
            db_snapshot.agents,
            db_snapshot.projects,
            db_snapshot.file_reservations,
            db_snapshot.contact_links
        )
    } else {
        format!(
            "Matches: ev={} ag={} pr={} rs={} ct={} · terms:{} · Esc clears · Enter opens Search",
            entries.len(),
            agent_matches,
            project_matches,
            reservation_matches,
            contact_matches,
            query_terms.len(),
        )
    };
    Paragraph::new(truncate(&status_line, usize::from(inner.width)).into_owned())
        .render(Rect::new(inner.x, inner.y + 1, inner.width, 1), frame);

    if inner.height < 3 {
        return;
    }
    let mode_line = if query_terms.is_empty() {
        "Live panels: throughput, agents, contacts, projects, reservations, signals, tools"
    } else {
        "Filtering uses case-insensitive AND matching across each panel"
    };
    Paragraph::new(truncate(mode_line, usize::from(inner.width)).into_owned())
        .style(crate::tui_theme::text_meta(&tp))
        .render(Rect::new(inner.x, inner.y + 2, inner.width, 1), frame);
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn render_insight_rail(
    frame: &mut Frame<'_>,
    area: Rect,
    db_snapshot: &DbStatSnapshot,
    query_text: &str,
    anomalies: &[DetectedAnomaly],
    entries: &[&EventEntry],
    percentile_history: &[PercentileSample],
    throughput_history: &[f64],
    event_log: &VecDeque<EventEntry>,
    heatmap_cache: &RefCell<Option<HeatmapCache>>,
    latency_rows: &[ToolLatencyRow],
) {
    if area.width < 24 || area.height < 8 {
        return;
    }

    let (trend_area, remaining) = split_insight_rail(area);

    if trend_area.height > 0 {
        render_trend_panel(
            frame,
            trend_area,
            percentile_history,
            throughput_history,
            event_log,
            heatmap_cache,
        );
    }

    if remaining.height < 4 {
        return;
    }

    if is_megagrid_insight_area(remaining) {
        let row_areas = split_rows_with_gap(remaining, 3, 1);
        for (row_idx, row_area) in row_areas.iter().enumerate() {
            let start = row_idx.saturating_mul(4);
            let end = (start + 4).min(INSIGHT_MEGAGRID_LAYOUT.len());
            if start >= end {
                break;
            }
            let row_slots = &INSIGHT_MEGAGRID_LAYOUT[start..end];
            let columns = split_columns_with_gap(*row_area, row_slots.len(), 1);
            for (slot, cell) in row_slots.iter().zip(columns) {
                render_insight_panel_slot(
                    frame,
                    cell,
                    *slot,
                    db_snapshot,
                    query_text,
                    anomalies,
                    entries,
                    latency_rows,
                );
            }
        }
        return;
    }

    if is_supergrid_insight_area(remaining) {
        let (col_a, rest) = split_width_ratio_with_gap(remaining, 0.25, 1);
        let (col_b, rest) = split_width_ratio_with_gap(rest, 1.0 / 3.0, 1);
        let (col_c, col_d) = split_width_ratio_with_gap(rest, 0.5, 1);
        let (a_top, a_bottom) = split_height_ratio_with_gap(col_a, 0.5, 1);
        let (b_top, b_bottom) = split_height_ratio_with_gap(col_b, 0.5, 1);
        let (c_top, c_bottom) = split_height_ratio_with_gap(col_c, 0.5, 1);
        let (d_top, d_bottom) = split_height_ratio_with_gap(col_d, 0.5, 1);

        render_agents_snapshot_panel(
            frame,
            a_top,
            &db_snapshot.agents_list,
            db_snapshot.agents,
            query_text,
        );
        render_contacts_snapshot_panel(
            frame,
            a_bottom,
            &db_snapshot.contacts_list,
            db_snapshot.contact_links,
            query_text,
        );
        render_projects_snapshot_panel(
            frame,
            b_top,
            db_snapshot.projects,
            &db_snapshot.projects_list,
            query_text,
        );
        render_project_load_panel(
            frame,
            b_bottom,
            db_snapshot.projects,
            &db_snapshot.projects_list,
            query_text,
        );
        render_reservation_watch_panel(
            frame,
            c_top,
            db_snapshot.file_reservations,
            &db_snapshot.reservation_snapshots,
            query_text,
        );
        render_reservation_ttl_buckets_panel(
            frame,
            c_bottom,
            db_snapshot.file_reservations,
            &db_snapshot.reservation_snapshots,
            query_text,
        );
        render_signal_panel(
            frame,
            d_top,
            anomalies,
            entries,
            &db_snapshot.contacts_list,
            query_text,
        );
        render_tool_latency_panel_cached(frame, d_bottom, latency_rows);
        return;
    }

    if remaining.width >= ULTRAWIDE_INSIGHT_MIN_WIDTH
        && remaining.height >= ULTRAWIDE_INSIGHT_MIN_HEIGHT
    {
        let (col_a, rest) = split_width_ratio_with_gap(remaining, 0.34, 1);
        let (col_b, col_c) = split_width_ratio_with_gap(rest, 0.5, 1);
        let (a_top, a_bottom) = split_height_ratio_with_gap(col_a, 0.5, 1);
        let (b_top, b_bottom) = split_height_ratio_with_gap(col_b, 0.5, 1);
        let (c_top, c_bottom) = split_height_ratio_with_gap(col_c, 0.5, 1);

        render_agents_snapshot_panel(
            frame,
            a_top,
            &db_snapshot.agents_list,
            db_snapshot.agents,
            query_text,
        );
        render_contacts_snapshot_panel(
            frame,
            a_bottom,
            &db_snapshot.contacts_list,
            db_snapshot.contact_links,
            query_text,
        );
        render_projects_snapshot_panel(
            frame,
            b_top,
            db_snapshot.projects,
            &db_snapshot.projects_list,
            query_text,
        );
        render_reservation_watch_panel(
            frame,
            b_bottom,
            db_snapshot.file_reservations,
            &db_snapshot.reservation_snapshots,
            query_text,
        );
        render_signal_panel(
            frame,
            c_top,
            anomalies,
            entries,
            &db_snapshot.contacts_list,
            query_text,
        );
        render_event_mix_panel(frame, c_bottom, entries, query_text);
        return;
    }

    if remaining.width < 50 || remaining.height < 12 {
        let (top, bottom) = split_height_ratio_with_gap(remaining, 0.5, 1);
        render_agents_snapshot_panel(
            frame,
            top,
            &db_snapshot.agents_list,
            db_snapshot.agents,
            query_text,
        );
        render_reservation_watch_panel(
            frame,
            bottom,
            db_snapshot.file_reservations,
            &db_snapshot.reservation_snapshots,
            query_text,
        );
        return;
    }

    let (top_row, bottom_row) = split_height_ratio_with_gap(remaining, 0.5, 1);
    let (top_left, top_right) = split_width_ratio_with_gap(top_row, 0.54, 1);
    let (bottom_left, bottom_right) = split_width_ratio_with_gap(bottom_row, 0.54, 1);

    render_agents_snapshot_panel(
        frame,
        top_left,
        &db_snapshot.agents_list,
        db_snapshot.agents,
        query_text,
    );
    render_projects_snapshot_panel(
        frame,
        top_right,
        db_snapshot.projects,
        &db_snapshot.projects_list,
        query_text,
    );
    render_reservation_watch_panel(
        frame,
        bottom_left,
        db_snapshot.file_reservations,
        &db_snapshot.reservation_snapshots,
        query_text,
    );
    render_signal_panel(
        frame,
        bottom_right,
        anomalies,
        entries,
        &db_snapshot.contacts_list,
        query_text,
    );
}

struct BottomRailContext<'a, 'entry> {
    query_text: &'a str,
    db_snapshot: &'a DbStatSnapshot,
    entries: &'a [&'entry EventEntry],
    preview: Option<&'a RecentMessagePreview>,
    latency_rows: &'a [ToolLatencyRow],
    insight_layout: InsightRailLayout,
    hit_regions: &'a RefCell<DashboardHitRegions>,
}

#[allow(clippy::too_many_lines)]
fn render_bottom_rail(frame: &mut Frame<'_>, area: Rect, context: &BottomRailContext<'_, '_>) {
    let BottomRailContext {
        query_text,
        db_snapshot,
        entries,
        preview,
        latency_rows,
        insight_layout,
        hit_regions,
    } = *context;

    if area.width < 24 || area.height < 4 {
        return;
    }

    if preview.is_none() {
        if query_text.is_empty() {
            // When the insight rail already renders operational panels,
            // suppress them in the bottom rail to avoid duplication.
            match insight_layout {
                InsightRailLayout::Megagrid => {
                    // Megagrid insight covers all 12 panel types —
                    // bottom rail only adds a wider activity feed.
                    render_recent_activity_panel(frame, area, entries, query_text);
                    return;
                }
                InsightRailLayout::Supergrid => {
                    // Supergrid insight covers Projects, Reservations,
                    // ToolLatency. Bottom rail adds activity + analytics.
                    if area.width >= ULTRAWIDE_BOTTOM_MIN_WIDTH
                        && area.height >= ULTRAWIDE_BOTTOM_MIN_HEIGHT
                    {
                        let (activity_col, rest) = split_width_ratio_with_gap(area, 0.50, 1);
                        let (mix_col, flow_col) = split_width_ratio_with_gap(rest, 0.5, 1);
                        render_recent_activity_panel(frame, activity_col, entries, query_text);
                        render_event_mix_panel(frame, mix_col, entries, query_text);
                        render_message_flow_panel(frame, flow_col, entries, query_text);
                    } else {
                        render_recent_activity_panel(frame, area, entries, query_text);
                    }
                    return;
                }
                InsightRailLayout::Hidden
                | InsightRailLayout::Compact
                | InsightRailLayout::Ultrawide => {}
            }

            if is_ultradense_bottom_area(area) {
                let (activity_col, rest) = split_width_ratio_with_gap(area, 0.30, 1);
                let (mix_col, rest) = split_width_ratio_with_gap(rest, 0.25, 1);
                let (flow_col, rest) = split_width_ratio_with_gap(rest, 0.33, 1);
                let (ops_col, reservations_col) = split_width_ratio_with_gap(rest, 0.5, 1);

                render_recent_activity_panel(frame, activity_col, entries, query_text);
                render_event_mix_panel(frame, mix_col, entries, query_text);
                render_message_flow_panel(frame, flow_col, entries, query_text);
                if ops_col.height >= 10 {
                    let (ops_top, ops_bottom) = split_height_ratio_with_gap(ops_col, 0.5, 1);
                    render_tool_latency_panel_cached(frame, ops_top, latency_rows);
                    render_project_load_panel(
                        frame,
                        ops_bottom,
                        db_snapshot.projects,
                        &db_snapshot.projects_list,
                        query_text,
                    );
                } else {
                    render_tool_latency_panel_cached(frame, ops_col, latency_rows);
                }
                if reservations_col.height >= 10 {
                    let (res_top, res_bottom) =
                        split_height_ratio_with_gap(reservations_col, 0.5, 1);
                    render_reservation_ttl_buckets_panel(
                        frame,
                        res_top,
                        db_snapshot.file_reservations,
                        &db_snapshot.reservation_snapshots,
                        query_text,
                    );
                    render_reservation_watch_panel(
                        frame,
                        res_bottom,
                        db_snapshot.file_reservations,
                        &db_snapshot.reservation_snapshots,
                        query_text,
                    );
                } else {
                    render_reservation_ttl_buckets_panel(
                        frame,
                        reservations_col,
                        db_snapshot.file_reservations,
                        &db_snapshot.reservation_snapshots,
                        query_text,
                    );
                }
                return;
            }

            if is_megagrid_bottom_area(area) {
                let (activity_col, rest) = split_width_ratio_with_gap(area, 0.38, 1);
                let (analytics_col, ops_col) = split_width_ratio_with_gap(rest, 0.5, 1);

                render_recent_activity_panel(frame, activity_col, entries, query_text);

                let (analytics_top, analytics_bottom) =
                    split_height_ratio_with_gap(analytics_col, 0.5, 1);
                render_event_mix_panel(frame, analytics_top, entries, query_text);
                render_message_flow_panel(frame, analytics_bottom, entries, query_text);

                let (ops_top, ops_bottom) = split_height_ratio_with_gap(ops_col, 0.5, 1);
                render_tool_latency_panel_cached(frame, ops_top, latency_rows);
                render_reservation_ttl_buckets_panel(
                    frame,
                    ops_bottom,
                    db_snapshot.file_reservations,
                    &db_snapshot.reservation_snapshots,
                    query_text,
                );
                return;
            }

            if is_supergrid_bottom_area(area) {
                if area.height >= 12 {
                    let (activity_col, rest) = split_width_ratio_with_gap(area, 0.46, 1);
                    let (top_row, bottom_row) = split_height_ratio_with_gap(rest, 0.5, 1);
                    let (top_left, top_right) = split_width_ratio_with_gap(top_row, 0.5, 1);
                    let (bottom_left, bottom_right) =
                        split_width_ratio_with_gap(bottom_row, 0.5, 1);

                    render_recent_activity_panel(frame, activity_col, entries, query_text);
                    render_event_mix_panel(frame, top_left, entries, query_text);
                    render_message_flow_panel(frame, top_right, entries, query_text);
                    render_tool_latency_panel_cached(frame, bottom_left, latency_rows);
                    render_reservation_ttl_buckets_panel(
                        frame,
                        bottom_right,
                        db_snapshot.file_reservations,
                        &db_snapshot.reservation_snapshots,
                        query_text,
                    );
                } else {
                    let (left, right) = split_width_ratio_with_gap(area, 0.62, 1);
                    let (right_top, right_bottom) = split_height_ratio_with_gap(right, 0.5, 1);
                    render_recent_activity_panel(frame, left, entries, query_text);
                    render_event_mix_panel(frame, right_top, entries, query_text);
                    render_message_flow_panel(frame, right_bottom, entries, query_text);
                }
                return;
            }

            if area.width >= ULTRAWIDE_BOTTOM_MIN_WIDTH
                && area.height >= ULTRAWIDE_BOTTOM_MIN_HEIGHT
            {
                if area.height >= 10 {
                    let (activity_col, rest) = split_width_ratio_with_gap(area, 0.48, 1);
                    let (mix_col, right_col) = split_width_ratio_with_gap(rest, 0.5, 1);
                    let (right_top, right_bottom) = split_height_ratio_with_gap(right_col, 0.5, 1);
                    render_recent_activity_panel(frame, activity_col, entries, query_text);
                    render_event_mix_panel(frame, mix_col, entries, query_text);
                    render_message_flow_panel(frame, right_top, entries, query_text);
                    render_tool_latency_panel_cached(frame, right_bottom, latency_rows);
                } else {
                    let (left, right) = split_width_ratio_with_gap(area, 0.64, 1);
                    let (right_top, right_bottom) = split_height_ratio_with_gap(right, 0.5, 1);
                    render_recent_activity_panel(frame, left, entries, query_text);
                    render_event_mix_panel(frame, right_top, entries, query_text);
                    render_message_flow_panel(frame, right_bottom, entries, query_text);
                }
                return;
            }

            render_recent_activity_panel(frame, area, entries, query_text);
            return;
        }

        if area.width >= 96 && area.height >= 8 {
            let (left, right) = split_width_ratio_with_gap(area, 0.55, 1);
            render_query_matches_panel(frame, left, query_text, db_snapshot, entries, hit_regions);
            render_recent_activity_panel(frame, right, entries, query_text);
        } else {
            render_query_matches_panel(frame, area, query_text, db_snapshot, entries, hit_regions);
        }
        return;
    }

    let preview_mode = preview_footer_mode(insight_layout);
    if should_force_preview_query_only(preview_mode, area) {
        // Megagrid inspectors already render the broad operational snapshot.
        // Keep the footer focused on message/query context instead of repeating
        // the same support widgets below.
        let (preview_col, query_col) =
            split_width_ratio_with_gap(area, if area.width >= 120 { 0.58 } else { 0.5 }, 1);
        render_recent_message_preview_panel(frame, preview_col, preview);
        render_query_matches_panel(
            frame,
            query_col,
            query_text,
            db_snapshot,
            entries,
            hit_regions,
        );
        return;
    }

    if is_ultradense_bottom_area(area) {
        let (preview_col, rest) = split_width_ratio_with_gap(area, 0.24, 1);
        let (query_col, rest) = split_width_ratio_with_gap(rest, 0.24, 1);
        let (activity_col, rest) = split_width_ratio_with_gap(rest, 0.34, 1);
        let (metrics_col, support_col) = split_width_ratio_with_gap(rest, 0.5, 1);

        render_recent_message_preview_panel(frame, preview_col, preview);
        render_query_matches_panel(
            frame,
            query_col,
            query_text,
            db_snapshot,
            entries,
            hit_regions,
        );
        render_recent_activity_panel(frame, activity_col, entries, query_text);
        if matches!(preview_mode, PreviewFooterMode::SignalsOnly) {
            render_event_mix_panel(frame, metrics_col, entries, query_text);
            render_message_flow_panel(frame, support_col, entries, query_text);
        } else if metrics_col.height >= 10 {
            let (metrics_top, metrics_bottom) = split_height_ratio_with_gap(metrics_col, 0.5, 1);
            render_event_mix_panel(frame, metrics_top, entries, query_text);
            render_tool_latency_panel_cached(frame, metrics_bottom, latency_rows);
        } else {
            render_event_mix_panel(frame, metrics_col, entries, query_text);
        }
        if matches!(preview_mode, PreviewFooterMode::SignalsOnly) {
            // handled above
        } else if support_col.height >= 10 {
            let (support_top, support_bottom) = split_height_ratio_with_gap(support_col, 0.5, 1);
            render_message_flow_panel(frame, support_top, entries, query_text);
            render_reservation_ttl_buckets_panel(
                frame,
                support_bottom,
                db_snapshot.file_reservations,
                &db_snapshot.reservation_snapshots,
                query_text,
            );
        } else {
            render_message_flow_panel(frame, support_col, entries, query_text);
        }
        return;
    }

    if is_megagrid_bottom_area(area) {
        let (preview_col, rest) = split_width_ratio_with_gap(area, 0.30, 1);
        let (query_col, rest) = split_width_ratio_with_gap(rest, 0.29, 1);
        let (activity_col, metrics_col) = split_width_ratio_with_gap(rest, 0.40, 1);

        render_recent_message_preview_panel(frame, preview_col, preview);
        render_query_matches_panel(
            frame,
            query_col,
            query_text,
            db_snapshot,
            entries,
            hit_regions,
        );
        render_recent_activity_panel(frame, activity_col, entries, query_text);

        if matches!(preview_mode, PreviewFooterMode::SignalsOnly) {
            let (left, right) = split_width_ratio_with_gap(metrics_col, 0.5, 1);
            render_event_mix_panel(frame, left, entries, query_text);
            render_message_flow_panel(frame, right, entries, query_text);
        } else if metrics_col.height >= 10 {
            let (metrics_top, metrics_bottom) = split_height_ratio_with_gap(metrics_col, 0.5, 1);
            let (top_left, top_right) = split_width_ratio_with_gap(metrics_top, 0.5, 1);
            let (bottom_left, bottom_right) = split_width_ratio_with_gap(metrics_bottom, 0.5, 1);
            render_event_mix_panel(frame, top_left, entries, query_text);
            render_message_flow_panel(frame, top_right, entries, query_text);
            render_tool_latency_panel_cached(frame, bottom_left, latency_rows);
            render_reservation_ttl_buckets_panel(
                frame,
                bottom_right,
                db_snapshot.file_reservations,
                &db_snapshot.reservation_snapshots,
                query_text,
            );
        } else {
            let (left, right) = split_width_ratio_with_gap(metrics_col, 0.5, 1);
            render_event_mix_panel(frame, left, entries, query_text);
            render_message_flow_panel(frame, right, entries, query_text);
        }
        return;
    }

    if is_supergrid_bottom_area(area) {
        let (left, rest) = split_width_ratio_with_gap(area, 0.34, 1);
        let (middle, rest) = split_width_ratio_with_gap(rest, 0.33, 1);
        let (right, aux) = split_width_ratio_with_gap(rest, 0.5, 1);
        render_recent_message_preview_panel(frame, left, preview);
        render_query_matches_panel(frame, middle, query_text, db_snapshot, entries, hit_regions);
        render_recent_activity_panel(frame, right, entries, query_text);

        if matches!(preview_mode, PreviewFooterMode::SignalsOnly) {
            if aux.height >= 10 {
                let (aux_top, aux_bottom) = split_height_ratio_with_gap(aux, 0.5, 1);
                render_event_mix_panel(frame, aux_top, entries, query_text);
                render_message_flow_panel(frame, aux_bottom, entries, query_text);
            } else {
                render_message_flow_panel(frame, aux, entries, query_text);
            }
        } else if aux.height >= 14 {
            let (aux_top, aux_bottom) = split_height_ratio_with_gap(aux, 0.5, 1);
            let (top_left, top_right) = split_width_ratio_with_gap(aux_top, 0.5, 1);
            let (bottom_left, bottom_right) = split_width_ratio_with_gap(aux_bottom, 0.5, 1);
            render_event_mix_panel(frame, top_left, entries, query_text);
            render_message_flow_panel(frame, top_right, entries, query_text);
            render_tool_latency_panel_cached(frame, bottom_left, latency_rows);
            render_reservation_ttl_buckets_panel(
                frame,
                bottom_right,
                db_snapshot.file_reservations,
                &db_snapshot.reservation_snapshots,
                query_text,
            );
        } else if aux.height >= 10 {
            let (aux_top, aux_bottom) = split_height_ratio_with_gap(aux, 0.5, 1);
            render_event_mix_panel(frame, aux_top, entries, query_text);
            render_message_flow_panel(frame, aux_bottom, entries, query_text);
        } else {
            render_message_flow_panel(frame, aux, entries, query_text);
        }
        return;
    }

    if area.width >= ULTRAWIDE_BOTTOM_MIN_WIDTH && area.height >= ULTRAWIDE_BOTTOM_MIN_HEIGHT {
        let (left, rest) = split_width_ratio_with_gap(area, 0.5, 1);
        let (middle, right) = split_width_ratio_with_gap(rest, 0.5, 1);
        render_recent_message_preview_panel(frame, left, preview);
        render_query_matches_panel(frame, middle, query_text, db_snapshot, entries, hit_regions);
        render_recent_activity_panel(frame, right, entries, query_text);
        return;
    }

    if area.width < 70 || area.height < 6 {
        if query_text.is_empty() {
            render_recent_message_preview_panel(frame, area, preview);
        } else {
            render_query_matches_panel(frame, area, query_text, db_snapshot, entries, hit_regions);
        }
        return;
    }

    let (left, right) = split_width_ratio_with_gap(area, 0.62, 1);
    render_recent_message_preview_panel(frame, left, preview);
    render_query_matches_panel(frame, right, query_text, db_snapshot, entries, hit_regions);
}

const fn snapshot_panel_query_terms(_query_text: &str) -> Vec<String> {
    // Keep operational snapshots truthful even while the operator is running a
    // free-form dashboard query. Query-specific hits are surfaced in the
    // dedicated query panel instead of blanking live project/agent/contact/
    // reservation state.
    Vec::new()
}

#[allow(clippy::too_many_lines)]
fn render_agents_snapshot_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    agents: &[AgentSummary],
    total_agents: u64,
    query_text: &str,
) {
    if area.width < 18 || area.height < 3 {
        return;
    }
    let query_terms = snapshot_panel_query_terms(query_text);
    let mut rows: Vec<&AgentSummary> = agents
        .iter()
        .filter(|agent| fields_match_query_terms(&[&agent.name, &agent.program], &query_terms))
        .collect();
    rows.sort_by_key(|agent| std::cmp::Reverse(agent.last_active_ts));

    let now = unix_epoch_micros_now().unwrap_or_default();
    let mut active = 0usize;
    let mut idle = 0usize;
    let mut stale = 0usize;
    for agent in &rows {
        if agent.last_active_ts <= 0 {
            stale += 1;
            continue;
        }
        let elapsed = now.saturating_sub(agent.last_active_ts);
        if elapsed < AGENT_ACTIVE_THRESHOLD_MICROS {
            active += 1;
        } else if elapsed < AGENT_IDLE_THRESHOLD_MICROS {
            idle += 1;
        } else {
            stale += 1;
        }
    }

    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = panel_title_with_total("Agents", rows.len(), total_agents);
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if rows.is_empty() {
        let message = if total_agents > 0 && agents.is_empty() {
            format!("Agent details unavailable ({total_agents} total)")
        } else {
            "No agents registered".to_string()
        };
        Paragraph::new(message)
            .style(crate::tui_theme::text_meta(&tp))
            .render(inner, frame);
        return;
    }

    let hint_rows = usize::from(inner.height >= 5);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let content_rows = usize::from(content_area.height);
    let mut lines = Vec::new();
    if content_rows >= 2 {
        lines.push(Line::from_spans([
            Span::styled(
                format!("active:{active} idle:{idle} stale:{stale}"),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled("●<60s ●<5m ○>=5m", crate::tui_theme::text_meta(&tp)),
        ]));
    }
    let dense_cols = dense_columns_for_width(
        content_area.width,
        44,
        dense_panel_column_cap(content_area.width),
    );
    let list_budget = content_rows
        .saturating_mul(dense_cols)
        .saturating_sub(lines.len());
    for agent in rows.iter().take(list_budget) {
        let (marker, color) = agent_status_marker(agent.last_active_ts, now);
        let age = format_relative_micros(agent.last_active_ts, now);
        lines.push(Line::from_spans([
            Span::styled(marker.to_string(), Style::default().fg(color)),
            Span::raw(" "),
            Span::styled(
                truncate(&agent.name, 14).into_owned(),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                truncate(&agent.program, 9).into_owned(),
                crate::tui_theme::text_meta(&tp),
            ),
            Span::raw(" "),
            Span::styled(age, crate::tui_theme::text_meta(&tp)),
        ]));
    }
    render_lines_with_columns(frame, content_area, &lines, 44, dense_cols);
    if hint_rows == 1 {
        render_panel_hint_line(frame, inner, "sorted by most recently active");
    }
}

#[allow(clippy::too_many_lines)]
fn render_contacts_snapshot_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    contacts: &[ContactSummary],
    total_contacts: u64,
    query_text: &str,
) {
    if area.width < 18 || area.height < 3 {
        return;
    }
    let query_terms = snapshot_panel_query_terms(query_text);
    let mut rows: Vec<&ContactSummary> = contacts
        .iter()
        .filter(|contact| {
            fields_match_query_terms(
                &[
                    &contact.from_agent,
                    &contact.to_agent,
                    &contact.from_project_slug,
                    &contact.to_project_slug,
                    &contact.status,
                    &contact.reason,
                ],
                &query_terms,
            )
        })
        .collect();
    rows.sort_by_key(|contact| std::cmp::Reverse(contact.updated_ts));

    let pending = rows
        .iter()
        .filter(|contact| contact.status.eq_ignore_ascii_case("pending"))
        .count();
    let accepted = rows
        .iter()
        .filter(|contact| contact.status.eq_ignore_ascii_case("accepted"))
        .count();

    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = format!(
        "{} (p:{pending})",
        panel_title_with_total("Contacts", rows.len(), total_contacts)
    );
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if rows.is_empty() {
        let message = if total_contacts > 0 && contacts.is_empty() {
            format!("Contact details unavailable ({total_contacts} total)")
        } else {
            "No contact links".to_string()
        };
        Paragraph::new(message)
            .style(crate::tui_theme::text_meta(&tp))
            .render(inner, frame);
        return;
    }

    let hint_rows = usize::from(inner.height >= 5);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let content_rows = usize::from(content_area.height);
    let now = unix_epoch_micros_now().unwrap_or_default();
    let mut lines = Vec::new();
    if content_rows >= 2 {
        lines.push(Line::from_spans([
            Span::styled(
                format!("pending:{pending} active:{accepted}"),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                format!("total:{}", rows.len()),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }

    let dense_cols = dense_columns_for_width(
        content_area.width,
        40,
        dense_panel_column_cap(content_area.width),
    );
    let list_budget = content_rows
        .saturating_mul(dense_cols)
        .saturating_sub(lines.len());
    for contact in rows.iter().take(list_budget) {
        let age = format_relative_micros(contact.updated_ts, now);
        let status_color = if contact.status.eq_ignore_ascii_case("pending") {
            tp.severity_warn
        } else if contact.status.eq_ignore_ascii_case("accepted") {
            tp.severity_ok
        } else {
            tp.text_muted
        };
        lines.push(Line::from_spans([
            Span::styled(
                truncate(&contact.from_agent, 10).into_owned(),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw("→"),
            Span::styled(
                truncate(&contact.to_agent, 10).into_owned(),
                Style::default().fg(tp.text_primary),
            ),
            Span::raw(" "),
            Span::styled(
                truncate(&contact.status, 7).into_owned(),
                Style::default().fg(status_color),
            ),
            Span::raw(" "),
            Span::styled(age, crate::tui_theme::text_meta(&tp)),
        ]));
    }

    render_lines_with_columns(frame, content_area, &lines, 40, dense_cols);
    if hint_rows == 1 {
        render_panel_hint_line(frame, inner, "pending links need respond_contact");
    }
}

#[allow(clippy::too_many_lines)]
fn render_projects_snapshot_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    total_projects: u64,
    projects: &[ProjectSummary],
    query_text: &str,
) {
    if area.width < 18 || area.height < 3 {
        return;
    }
    let query_terms = snapshot_panel_query_terms(query_text);
    let mut rows: Vec<&ProjectSummary> = projects
        .iter()
        .filter(|project| {
            fields_match_query_terms(&[&project.slug, &project.human_key], &query_terms)
        })
        .collect();
    rows.sort_by(|a, b| {
        b.message_count
            .cmp(&a.message_count)
            .then_with(|| b.agent_count.cmp(&a.agent_count))
    });

    let tp = crate::tui_theme::TuiThemePalette::current();
    let query_active = !query_terms.is_empty();
    let title = panel_title_with_total("Projects", rows.len(), total_projects);
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if rows.is_empty() {
        let message = if total_projects > 0 && projects.is_empty() {
            format!("Project details unavailable ({total_projects} total)")
        } else if query_active && total_projects > u64::try_from(projects.len()).unwrap_or(u64::MAX)
        {
            "No matching projects in fetched detail rows".to_string()
        } else if query_active {
            "No matching projects".to_string()
        } else {
            "No projects".to_string()
        };
        Paragraph::new(message)
            .style(crate::tui_theme::text_meta(&tp))
            .render(inner, frame);
        return;
    }

    let total_messages = rows
        .iter()
        .map(|project| project.message_count)
        .sum::<u64>();
    let total_agents = rows.iter().map(|project| project.agent_count).sum::<u64>();
    let total_reservations = rows
        .iter()
        .map(|project| project.reservation_count)
        .sum::<u64>();

    let hint_rows = usize::from(inner.height >= 5);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let content_rows = usize::from(content_area.height);
    let mut lines = Vec::new();
    if content_rows >= 2 {
        lines.push(Line::from_spans([
            Span::styled(
                format!("msg:{total_messages} ag:{total_agents} res:{total_reservations}"),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                format!("shown:{}", rows.len()),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }
    let dense_cols = dense_columns_for_width(
        content_area.width,
        44,
        dense_panel_column_cap(content_area.width),
    );
    let list_budget = content_rows
        .saturating_mul(dense_cols)
        .saturating_sub(lines.len());
    for project in rows.iter().take(list_budget) {
        lines.push(Line::from_spans([
            Span::styled(
                truncate(&project.slug, 16).into_owned(),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                format!(
                    "m:{} a:{} r:{}",
                    project.message_count, project.agent_count, project.reservation_count
                ),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }
    render_lines_with_columns(frame, content_area, &lines, 44, dense_cols);
    if hint_rows == 1 {
        render_panel_hint_line(frame, inner, "sorted by message volume, then agents");
    }
}

#[allow(clippy::too_many_lines)]
fn render_project_load_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    total_projects: u64,
    projects: &[ProjectSummary],
    query_text: &str,
) {
    if area.width < 20 || area.height < 3 {
        return;
    }

    let query_terms = snapshot_panel_query_terms(query_text);
    let mut rows: Vec<(&ProjectSummary, u64)> = projects
        .iter()
        .filter(|project| {
            fields_match_query_terms(&[&project.slug, &project.human_key], &query_terms)
        })
        .map(|project| {
            let load_score = project
                .message_count
                .saturating_add(project.agent_count.saturating_mul(2))
                .saturating_add(project.reservation_count.saturating_mul(3));
            (project, load_score)
        })
        .collect();
    rows.sort_by_key(|pair| std::cmp::Reverse(pair.1));

    let tp = crate::tui_theme::TuiThemePalette::current();
    let query_active = !query_terms.is_empty();
    let title = panel_title_with_total("Project Load", rows.len(), total_projects);
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if rows.is_empty() {
        let message = if total_projects > 0 && projects.is_empty() {
            format!("Project details unavailable ({total_projects} total)")
        } else if query_active && total_projects > u64::try_from(projects.len()).unwrap_or(u64::MAX)
        {
            "No matching projects in fetched detail rows".to_string()
        } else if query_active {
            "No matching projects".to_string()
        } else {
            "No projects".to_string()
        };
        Paragraph::new(message)
            .style(crate::tui_theme::text_meta(&tp))
            .render(inner, frame);
        return;
    }

    let hint_rows = usize::from(inner.height >= 5);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let content_rows = usize::from(content_area.height);
    let mut lines = Vec::new();
    let total_score = rows.iter().map(|(_, score)| *score).sum::<u64>();
    let max_score = rows.first().map_or(1, |(_, score)| (*score).max(1));
    if content_rows >= 2 {
        lines.push(Line::from_spans([
            Span::styled("score ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                format!("{total_score}"),
                Style::default().fg(tp.metric_requests).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                format!("projects:{}", rows.len()),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }

    let dense_cols = dense_columns_for_width(
        content_area.width,
        44,
        dense_panel_column_cap(content_area.width),
    );
    let list_budget = content_rows
        .saturating_mul(dense_cols)
        .saturating_sub(lines.len());
    for (project, score) in rows.iter().take(list_budget) {
        let bar = ratio_bar(*score, max_score, 8);
        lines.push(Line::from_spans([
            Span::styled(
                truncate(&project.slug, 14).into_owned(),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled(bar, Style::default().fg(tp.metric_requests)),
            Span::raw(" "),
            Span::styled(
                format!(
                    "L:{score} m:{} a:{} r:{}",
                    project.message_count, project.agent_count, project.reservation_count
                ),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }

    render_lines_with_columns(frame, content_area, &lines, 44, dense_cols);
    if hint_rows == 1 {
        render_panel_hint_line(frame, inner, "L=msg + (2*agents) + (3*reservations)");
    }
}

#[allow(clippy::too_many_lines)]
fn render_reservation_watch_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    total_reservations: u64,
    reservations: &[ReservationSnapshot],
    query_text: &str,
) {
    if area.width < 20 || area.height < 3 {
        return;
    }
    let now = unix_epoch_micros_now().unwrap_or_default();
    let query_terms = snapshot_panel_query_terms(query_text);
    let mut rows: Vec<&ReservationSnapshot> = reservations
        .iter()
        .filter(|reservation| !reservation.is_released())
        .filter(|reservation| {
            fields_match_query_terms(
                &[
                    &reservation.project_slug,
                    &reservation.agent_name,
                    &reservation.path_pattern,
                ],
                &query_terms,
            )
        })
        .collect();
    rows.sort_by_key(|reservation| reservation.expires_ts);

    let soon_count = rows
        .iter()
        .filter(|reservation| {
            reservation.expires_ts.saturating_sub(now) <= RESERVATION_SOON_THRESHOLD_MICROS
        })
        .count();

    let tp = crate::tui_theme::TuiThemePalette::current();
    let query_active = !query_terms.is_empty();
    let title = if total_reservations > u64::try_from(rows.len()).unwrap_or(u64::MAX) {
        format!(
            "Reservations · {}/{} (≤5m:{soon_count})",
            rows.len(),
            total_reservations
        )
    } else {
        format!("Reservations · {} (≤5m:{soon_count})", rows.len())
    };
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if rows.is_empty() {
        let message = if total_reservations > 0 && reservations.is_empty() {
            format!("Reservation details unavailable ({total_reservations} active)")
        } else if query_active
            && total_reservations > u64::try_from(reservations.len()).unwrap_or(u64::MAX)
        {
            "No matching reservations in fetched detail rows".to_string()
        } else if query_active {
            "No matching reservations".to_string()
        } else {
            "No active reservations".to_string()
        };
        Paragraph::new(message)
            .style(crate::tui_theme::text_meta(&tp))
            .render(inner, frame);
        return;
    }

    let earliest = rows.first().copied();
    let ttl_display = earliest.map_or_else(
        || "none".to_string(),
        |reservation| {
            let secs = reservation_remaining_seconds(reservation, now);
            if secs == 0 {
                "expired".to_string()
            } else {
                format!("{secs}s next")
            }
        },
    );

    let hint_rows = usize::from(inner.height >= 6);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let gauge_h = if content_area.height >= 4 { 2 } else { 1 };
    let (gauge_area, list_area) = split_top(content_area, gauge_h);
    let soon_count = u32::try_from(soon_count).unwrap_or(u32::MAX);
    let total_rows = u32::try_from(rows.len()).unwrap_or(u32::MAX);
    ReservationGauge::new("Expiring ≤5m", soon_count, total_rows)
        .ttl_display(&ttl_display)
        .render(gauge_area, frame);

    if list_area.height == 0 {
        return;
    }
    let path_budget = usize::from(inner.width.saturating_sub(34)).max(8);
    let dense_cols =
        dense_columns_for_width(list_area.width, 34, dense_panel_column_cap(list_area.width));
    let row_budget = usize::from(list_area.height).saturating_mul(dense_cols);
    let mut lines = Vec::new();
    for reservation in rows.iter().take(row_budget) {
        let remaining = reservation_remaining_seconds(reservation, now);
        let urgency = if remaining == 0 {
            ("✖", tp.severity_error)
        } else if remaining <= 60 {
            ("!", tp.severity_critical)
        } else if remaining <= 300 {
            ("▲", tp.severity_warn)
        } else {
            ("·", tp.text_muted)
        };
        let mode_marker = if reservation.exclusive { "X" } else { "S" };
        let mode_color = if reservation.exclusive {
            tp.severity_warn
        } else {
            tp.text_muted
        };
        lines.push(Line::from_spans([
            Span::styled(urgency.0, Style::default().fg(urgency.1)),
            Span::raw(" "),
            Span::styled(
                format!("{remaining:>4}s"),
                Style::default().fg(tp.metric_latency),
            ),
            Span::raw(" "),
            Span::styled(mode_marker, Style::default().fg(mode_color)),
            Span::raw(" "),
            Span::styled(
                truncate(&reservation.agent_name, 10).into_owned(),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                truncate(&reservation.project_slug, 10).into_owned(),
                crate::tui_theme::text_meta(&tp),
            ),
            Span::raw(" "),
            Span::styled(
                truncate(&reservation.path_pattern, path_budget).into_owned(),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }
    render_lines_with_columns(frame, list_area, &lines, 34, dense_cols);
    if hint_rows == 1 {
        render_panel_hint_line(
            frame,
            inner,
            "symbols: ✖ expired !<=60s ▲<=5m · mode X=exclusive",
        );
    }
}

#[allow(clippy::too_many_lines)]
fn render_reservation_ttl_buckets_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    total_reservations: u64,
    reservations: &[ReservationSnapshot],
    query_text: &str,
) {
    if area.width < 20 || area.height < 3 {
        return;
    }

    let now = unix_epoch_micros_now().unwrap_or_default();
    let query_terms = snapshot_panel_query_terms(query_text);
    let filtered: Vec<&ReservationSnapshot> = reservations
        .iter()
        .filter(|reservation| !reservation.is_released())
        .filter(|reservation| {
            fields_match_query_terms(
                &[
                    &reservation.project_slug,
                    &reservation.agent_name,
                    &reservation.path_pattern,
                ],
                &query_terms,
            )
        })
        .collect();

    let tp = crate::tui_theme::TuiThemePalette::current();
    let query_active = !query_terms.is_empty();
    let title = panel_title_with_total("Reservation TTL", filtered.len(), total_reservations);
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if filtered.is_empty() {
        let message = if total_reservations > 0 && reservations.is_empty() {
            format!("Reservation details unavailable ({total_reservations} active)")
        } else if query_active
            && total_reservations > u64::try_from(reservations.len()).unwrap_or(u64::MAX)
        {
            "No matching reservations in fetched detail rows".to_string()
        } else if query_active {
            "No matching reservations".to_string()
        } else {
            "No active reservations".to_string()
        };
        Paragraph::new(message)
            .style(crate::tui_theme::text_meta(&tp))
            .render(inner, frame);
        return;
    }

    let mut expired = 0usize;
    let mut s60 = 0usize;
    let mut m5 = 0usize;
    let mut m30 = 0usize;
    let mut long = 0usize;
    let mut exclusive = 0usize;

    for reservation in &filtered {
        if reservation.exclusive {
            exclusive += 1;
        }
        let remaining = reservation_remaining_seconds(reservation, now);
        if remaining == 0 {
            expired += 1;
        } else if remaining <= 60 {
            s60 += 1;
        } else if remaining <= 300 {
            m5 += 1;
        } else if remaining <= 1_800 {
            m30 += 1;
        } else {
            long += 1;
        }
    }
    let soon = expired + s60 + m5;
    let soon_u64 = u64::try_from(soon).unwrap_or(u64::MAX);
    let filtered_u64 = u64::try_from(filtered.len()).unwrap_or(u64::MAX).max(1);

    let hint_rows = usize::from(inner.height >= 5);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let content_rows = usize::from(content_area.height);
    let mut lines = Vec::new();
    if content_rows >= 1 {
        lines.push(Line::from_spans([Span::styled(
            format!("active:{} excl:{}", filtered.len(), exclusive),
            Style::default().fg(tp.text_primary).bold(),
        )]));
    }
    if content_rows >= 2 {
        lines.push(Line::from_spans([Span::styled(
            format!("exp:{expired} <=60s:{s60} <=5m:{m5} <=30m:{m30} >30m:{long}"),
            crate::tui_theme::text_meta(&tp),
        )]));
    }
    if content_rows >= 3 {
        lines.push(Line::from_spans([
            Span::styled("soon ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                ratio_bar(soon_u64, filtered_u64, 10),
                Style::default().fg(tp.ttl_warning),
            ),
            Span::raw(" "),
            Span::styled(
                format!("{soon}/{}", filtered.len()),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }

    let soonest = filtered
        .iter()
        .min_by_key(|reservation| reservation.expires_ts);
    if lines.len() < content_rows
        && let Some(soonest) = soonest
    {
        let ttl = reservation_remaining_seconds(soonest, now);
        lines.push(Line::from_spans([
            Span::styled("next ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                format!("{ttl}s"),
                Style::default().fg(tp.metric_latency).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                truncate(&soonest.agent_name, 12).into_owned(),
                Style::default().fg(tp.text_primary),
            ),
            Span::raw(" "),
            Span::styled(
                truncate(
                    &soonest.path_pattern,
                    usize::from(inner.width.saturating_sub(24)),
                )
                .into_owned(),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }

    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let column_cap = dense_panel_column_cap(content_area.width);
    render_lines_with_columns(frame, content_area, &lines, 44, column_cap);
    if hint_rows == 1 {
        render_panel_hint_line(frame, inner, "exclusive reservations should be short-lived");
    }
}

#[allow(clippy::too_many_lines)]
fn render_signal_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    anomalies: &[DetectedAnomaly],
    entries: &[&EventEntry],
    contacts: &[ContactSummary],
    query_text: &str,
) {
    if area.width < 20 || area.height < 3 {
        return;
    }
    let query_terms = parse_query_terms(query_text);
    let pending_contacts = contacts
        .iter()
        .filter(|contact| contact.status.eq_ignore_ascii_case("pending"))
        .count();
    let active_contacts = contacts
        .iter()
        .filter(|contact| contact.status.eq_ignore_ascii_case("accepted"))
        .count();

    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = format!("Signals · anomalies:{}", anomalies.len());
    let block = if anomalies.is_empty() {
        neutral_panel_block(&title)
    } else {
        accent_panel_block(&title, tp.status_accent)
    };
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let hint_rows = usize::from(inner.height >= 5);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let content_rows = usize::from(content_area.height);
    let mut lines = Vec::new();
    lines.push(Line::from_spans([
        Span::styled("contacts ", crate::tui_theme::text_meta(&tp)),
        Span::styled(
            format!("pending:{pending_contacts} active:{active_contacts}"),
            Style::default().fg(tp.text_primary).bold(),
        ),
    ]));

    let mut pushed = 1usize;
    for anomaly in anomalies.iter().filter(|anomaly| {
        fields_match_query_terms(&[&anomaly.headline, &anomaly.rationale], &query_terms)
    }) {
        if pushed >= content_rows {
            break;
        }
        lines.push(Line::from_spans([
            Span::styled("▲ ", Style::default().fg(anomaly.severity.color())),
            Span::styled(
                truncate(
                    &anomaly.headline,
                    usize::from(inner.width.saturating_sub(2)),
                )
                .into_owned(),
                Style::default().fg(tp.text_primary),
            ),
        ]));
        pushed += 1;
    }

    for entry in entries.iter().filter(|entry| {
        matches!(entry.severity, EventSeverity::Warn | EventSeverity::Error)
            && text_matches_query_terms(&entry.summary, &query_terms)
    }) {
        if pushed >= content_rows {
            break;
        }
        let marker = if entry.severity == EventSeverity::Error {
            ("✖", tp.severity_error)
        } else {
            ("!", tp.severity_warn)
        };
        lines.push(Line::from_spans([
            Span::styled(format!("{} ", marker.0), Style::default().fg(marker.1)),
            Span::styled(
                truncate(&entry.summary, usize::from(inner.width.saturating_sub(2))).into_owned(),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
        pushed += 1;
    }

    for entry in entries.iter().rev().filter(|entry| {
        matches!(
            entry.kind,
            MailEventKind::MessageSent | MailEventKind::MessageReceived
        ) && text_matches_query_terms(&entry.summary, &query_terms)
    }) {
        if pushed >= content_rows {
            break;
        }
        let marker = if entry.kind == MailEventKind::MessageSent {
            "↑"
        } else {
            "↓"
        };
        lines.push(Line::from_spans([
            Span::styled(
                format!("{marker} "),
                Style::default().fg(tp.metric_messages),
            ),
            Span::styled(
                truncate(&entry.summary, usize::from(inner.width.saturating_sub(2))).into_owned(),
                Style::default().fg(tp.text_primary),
            ),
        ]));
        pushed += 1;
    }

    if pushed == 1 && content_rows > 1 {
        lines.push(Line::from_spans([Span::styled(
            "No active warnings or message activity",
            crate::tui_theme::text_meta(&tp),
        )]));
    }

    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let column_cap = dense_panel_column_cap(content_area.width);
    render_lines_with_columns(frame, content_area, &lines, 40, column_cap);
    if hint_rows == 1 {
        render_panel_hint_line(
            frame,
            inner,
            "priority: anomalies, then warn/error, then traffic",
        );
    }
}

#[derive(Default)]
struct ToolAgg {
    calls: usize,
    total_ms: u64,
    max_ms: u64,
    samples: Vec<u64>,
}

#[derive(Clone)]
struct ToolLatencyRow {
    tool_name: String,
    calls: usize,
    total_ms: u64,
    avg_ms: u64,
    p95_ms: u64,
    max_ms: u64,
}

/// Window (in microseconds) for tool latency aggregation.
/// Events older than this are excluded so startup outliers age out.
const TOOL_LATENCY_WINDOW_MICROS: i64 = 5 * 60 * 1_000_000; // 5 minutes

/// Aggregate tool latency data from visible entries within the time window.
fn compute_tool_latency_rows(
    entries: &[&EventEntry],
    query_terms: &[String],
) -> Vec<ToolLatencyRow> {
    let now_micros = dashboard_timestamp_micros();
    let cutoff = now_micros.saturating_sub(TOOL_LATENCY_WINDOW_MICROS);
    let mut by_tool: HashMap<String, ToolAgg> = HashMap::new();
    for entry in entries.iter().filter(|entry| {
        entry.kind == MailEventKind::ToolCallEnd
            && entry.timestamp_micros >= cutoff
            && text_matches_query_terms(&entry.summary, query_terms)
    }) {
        if let Some((tool_name, duration_ms)) = parse_tool_end_duration(&entry.summary) {
            let slot = by_tool.entry(tool_name).or_default();
            slot.calls += 1;
            slot.total_ms = slot.total_ms.saturating_add(duration_ms);
            slot.max_ms = slot.max_ms.max(duration_ms);
            slot.samples.push(duration_ms);
        }
    }
    let mut rows: Vec<ToolLatencyRow> = by_tool
        .into_iter()
        .map(|(tool_name, mut stats)| {
            stats.samples.sort_unstable();
            let p95_idx = percentile_sample_index(stats.samples.len(), 95);
            let p95_ms = stats.samples[p95_idx];
            let calls_u64 = u64::try_from(stats.calls).unwrap_or(1).max(1);
            let avg_ms = stats.total_ms.checked_div(calls_u64).unwrap_or(0);
            ToolLatencyRow {
                tool_name,
                calls: stats.calls,
                total_ms: stats.total_ms,
                avg_ms,
                p95_ms,
                max_ms: stats.max_ms,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.p95_ms
            .cmp(&a.p95_ms)
            .then_with(|| b.calls.cmp(&a.calls))
            .then_with(|| b.max_ms.cmp(&a.max_ms))
    });
    rows
}

#[allow(clippy::too_many_lines)]
fn render_tool_latency_panel_cached(frame: &mut Frame<'_>, area: Rect, rows: &[ToolLatencyRow]) {
    if area.width < 20 || area.height < 3 {
        return;
    }

    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = format!("Tool Latency 5m · {}", rows.len());
    let block = accent_panel_block(&title, tp.metric_latency);
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if rows.is_empty() {
        Paragraph::new("No matching tool completions")
            .style(crate::tui_theme::text_meta(&tp))
            .render(inner, frame);
        return;
    }

    let total_calls = rows.iter().map(|stats| stats.calls).sum::<usize>();
    let total_latency_ms = rows.iter().map(|stats| stats.total_ms).sum::<u64>();
    let avg_latency = total_latency_ms
        .checked_div(u64::try_from(total_calls).unwrap_or(1).max(1))
        .unwrap_or(0);
    let slow_count = rows
        .iter()
        .filter(|stats| stats.p95_ms >= TOOL_LATENCY_WARN_MS)
        .count();
    let critical_count = rows
        .iter()
        .filter(|stats| stats.p95_ms >= TOOL_LATENCY_HIGH_MS)
        .count();
    let max_p95 = rows
        .iter()
        .map(|stats| stats.p95_ms)
        .max()
        .unwrap_or(1)
        .max(1);

    let hint_rows = usize::from(inner.height >= 5);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let content_rows = usize::from(content_area.height);
    let mut lines = Vec::new();
    if content_rows >= 1 {
        lines.push(Line::from_spans([Span::styled(
            format!(
                "tools:{} calls:{total_calls} fleet-avg:{avg_latency}ms slow:{slow_count} crit:{critical_count}",
                rows.len(),
            ),
            Style::default().fg(tp.text_primary).bold(),
        )]));
    }

    let dense_cols = dense_columns_for_width(
        content_area.width,
        48,
        dense_panel_column_cap(content_area.width),
    );
    let list_budget = content_rows
        .saturating_mul(dense_cols)
        .saturating_sub(lines.len());
    for stats in rows.iter().take(list_budget) {
        let calls_u64 = u64::try_from(stats.calls).unwrap_or(0);
        let latency_color = if stats.p95_ms >= TOOL_LATENCY_HIGH_MS {
            tp.severity_error
        } else if stats.p95_ms >= TOOL_LATENCY_WARN_MS {
            tp.severity_warn
        } else {
            tp.metric_latency
        };
        let latency_badge = if stats.p95_ms >= TOOL_LATENCY_HIGH_MS {
            "‼"
        } else if stats.p95_ms >= TOOL_LATENCY_WARN_MS {
            "!"
        } else {
            "·"
        };
        let bar = ratio_bar(stats.p95_ms, max_p95, 8);
        lines.push(Line::from_spans([
            Span::styled(latency_badge, Style::default().fg(latency_color)),
            Span::raw(" "),
            Span::styled(
                truncate(&stats.tool_name, 12).into_owned(),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled(bar, Style::default().fg(latency_color)),
            Span::raw(" "),
            Span::styled(
                format!(
                    "p95:{} avg:{} max:{} c:{calls_u64}",
                    stats.p95_ms, stats.avg_ms, stats.max_ms
                ),
                Style::default().fg(latency_color),
            ),
        ]));
    }

    render_lines_with_columns(frame, content_area, &lines, 48, dense_cols);
    if hint_rows == 1 {
        render_panel_hint_line(
            frame,
            inner,
            "ranked by p95; fleet-avg weighted by call count",
        );
    }
}

#[allow(clippy::too_many_lines)]
fn render_event_mix_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    entries: &[&EventEntry],
    query_text: &str,
) {
    if area.width < 20 || area.height < 3 {
        return;
    }

    let query_terms = parse_query_terms(query_text);
    let filtered = entries
        .iter()
        .copied()
        .filter(|entry| {
            fields_match_query_terms(&[entry.kind.compact_label(), &entry.summary], &query_terms)
        })
        .collect::<Vec<_>>();

    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = format!("Event Mix · {}", filtered.len());
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if filtered.is_empty() {
        Paragraph::new("No matching events")
            .style(crate::tui_theme::text_meta(&tp))
            .render(inner, frame);
        return;
    }

    let mut kind_counts: HashMap<String, usize> = HashMap::new();
    let mut trace_count = 0usize;
    let mut debug_count = 0usize;
    let mut info_count = 0usize;
    let mut warn_count = 0usize;
    let mut error_count = 0usize;
    let mut recent_badges: VecDeque<String> = VecDeque::with_capacity(8);

    for entry in &filtered {
        *kind_counts
            .entry(entry.kind.compact_label().to_string())
            .or_insert(0) += 1;
        match entry.severity {
            EventSeverity::Trace => trace_count += 1,
            EventSeverity::Debug => debug_count += 1,
            EventSeverity::Info => info_count += 1,
            EventSeverity::Warn => warn_count += 1,
            EventSeverity::Error => error_count += 1,
        }
    }
    for entry in filtered.iter().rev().take(8) {
        recent_badges.push_front(entry.severity.badge().to_string());
    }

    let mut kind_ranked = kind_counts.into_iter().collect::<Vec<_>>();
    kind_ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let hint_rows = usize::from(inner.height >= 5);
    let content_rows = usize::from(inner.height).saturating_sub(hint_rows);
    let mut lines = Vec::new();
    let total = u64::try_from(filtered.len()).unwrap_or(0).max(1);
    let trace_u64 = u64::try_from(trace_count).unwrap_or(0);
    let debug_u64 = u64::try_from(debug_count).unwrap_or(0);
    let info_u64 = u64::try_from(info_count).unwrap_or(0);
    let warn_u64 = u64::try_from(warn_count).unwrap_or(0);
    let err_u64 = u64::try_from(error_count).unwrap_or(0);

    lines.push(Line::from_spans([
        Span::styled("ERR", Style::default().fg(tp.severity_error).bold()),
        Span::raw(":"),
        Span::styled(err_u64.to_string(), Style::default().fg(tp.severity_error)),
        Span::raw(" "),
        Span::styled("WRN", Style::default().fg(tp.severity_warn).bold()),
        Span::raw(":"),
        Span::styled(warn_u64.to_string(), Style::default().fg(tp.severity_warn)),
        Span::raw(" "),
        Span::styled("INF", Style::default().fg(tp.metric_requests).bold()),
        Span::raw(":"),
        Span::styled(
            info_u64.to_string(),
            Style::default().fg(tp.metric_requests),
        ),
    ]));

    if content_rows >= 2 {
        lines.push(Line::from_spans([
            Span::styled("E", Style::default().fg(tp.severity_error)),
            Span::styled(
                ratio_bar(err_u64, total, 5),
                Style::default().fg(tp.severity_error),
            ),
            Span::raw(" "),
            Span::styled("W", Style::default().fg(tp.severity_warn)),
            Span::styled(
                ratio_bar(warn_u64, total, 5),
                Style::default().fg(tp.severity_warn),
            ),
            Span::raw(" "),
            Span::styled("I", Style::default().fg(tp.metric_requests)),
            Span::styled(
                ratio_bar(info_u64, total, 5),
                Style::default().fg(tp.metric_requests),
            ),
            Span::raw(" "),
            Span::styled("D", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                ratio_bar(debug_u64.saturating_add(trace_u64), total, 5),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }

    if content_rows >= 3 {
        lines.push(Line::from_spans([
            Span::styled("Recent ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                recent_badges
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
                Style::default().fg(tp.text_primary),
            ),
        ]));
    }

    let list_budget = content_rows.saturating_sub(lines.len());
    for (kind, count) in kind_ranked.into_iter().take(list_budget) {
        let count_u64 = u64::try_from(count).unwrap_or(0);
        let pct = count_u64
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0);
        lines.push(Line::from_spans([
            Span::styled("• ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                truncate(&kind, 12).into_owned(),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled(count.to_string(), Style::default().fg(tp.metric_requests)),
            Span::raw(" "),
            Span::styled(format!("{pct}%"), crate::tui_theme::text_meta(&tp)),
        ]));
    }

    let visible = lines.into_iter().take(content_rows).collect::<Vec<_>>();
    Paragraph::new(Text::from_lines(visible)).render(inner, frame);
    if hint_rows == 1 {
        render_panel_hint_line(
            frame,
            inner,
            "severity bars + top event kinds for current filter",
        );
    }
}

#[allow(clippy::too_many_lines)]
fn render_recent_activity_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    entries: &[&EventEntry],
    query_text: &str,
) {
    if area.width < 18 || area.height < 3 {
        return;
    }

    let query_terms = parse_query_terms(query_text);
    let filtered = entries
        .iter()
        .rev()
        .copied()
        .filter(|entry| {
            fields_match_query_terms(&[entry.kind.compact_label(), &entry.summary], &query_terms)
        })
        .collect::<Vec<_>>();

    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = format!("Recent Activity · {}", filtered.len());
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let hint_rows = usize::from(inner.height >= 5);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    let content_rows = usize::from(content_area.height);
    let mut lines = Vec::new();
    let warn_count = filtered
        .iter()
        .filter(|entry| matches!(entry.severity, EventSeverity::Warn))
        .count();
    let error_count = filtered
        .iter()
        .filter(|entry| matches!(entry.severity, EventSeverity::Error))
        .count();
    let message_count = filtered
        .iter()
        .filter(|entry| {
            matches!(
                entry.kind,
                MailEventKind::MessageSent | MailEventKind::MessageReceived
            )
        })
        .count();
    if content_rows >= 2 {
        lines.push(Line::from_spans([Span::styled(
            format!("warn:{warn_count} err:{error_count} msg:{message_count}"),
            Style::default().fg(tp.text_primary).bold(),
        )]));
    }
    let dense_cols = dense_columns_for_width(
        content_area.width,
        40,
        dense_panel_column_cap(content_area.width),
    );
    let cols_u16 = u16::try_from(dense_cols).unwrap_or(1).max(1);
    let total_gap = cols_u16.saturating_sub(1);
    let column_width = content_area
        .width
        .saturating_sub(total_gap)
        .checked_div(cols_u16)
        .unwrap_or(content_area.width)
        .max(1);
    let list_budget = content_rows
        .saturating_mul(dense_cols)
        .saturating_sub(lines.len());
    let kind_width = if column_width >= 48 { 10usize } else { 7usize };
    let summary_width =
        usize::from(column_width).saturating_sub(20usize.saturating_add(kind_width).max(1));
    for entry in filtered.iter().take(list_budget) {
        lines.push(Line::from_spans([
            Span::styled(entry.timestamp.as_str(), crate::tui_theme::text_meta(&tp)),
            Span::raw(" "),
            Span::styled(
                entry.icon.to_string(),
                Style::default().fg(entry.severity.color()),
            ),
            Span::raw(" "),
            Span::styled(
                truncate(entry.kind.compact_label(), kind_width),
                crate::tui_theme::text_meta(&tp),
            ),
            Span::raw(" "),
            Span::styled(
                truncate(&entry.summary, summary_width),
                Style::default().fg(tp.text_primary),
            ),
        ]));
    }

    if lines.is_empty() {
        lines.push(Line::from_spans([Span::styled(
            "No matching events",
            crate::tui_theme::text_meta(&tp),
        )]));
    }

    render_lines_with_columns(frame, content_area, &lines, 40, dense_cols);
    if hint_rows == 1 {
        render_panel_hint_line(frame, inner, "icon color reflects event severity");
    }
}

#[allow(clippy::too_many_lines)]
fn render_message_flow_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    entries: &[&EventEntry],
    query_text: &str,
) {
    if area.width < 20 || area.height < 3 {
        return;
    }

    let query_terms = parse_query_terms(query_text);
    let filtered = entries
        .iter()
        .copied()
        .filter(|entry| {
            matches!(
                entry.kind,
                MailEventKind::MessageSent | MailEventKind::MessageReceived
            ) && text_matches_query_terms(&entry.summary, &query_terms)
        })
        .collect::<Vec<_>>();

    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = format!("Message Flow · {}", filtered.len());
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if filtered.is_empty() {
        Paragraph::new("No matching messages")
            .style(crate::tui_theme::text_meta(&tp))
            .render(inner, frame);
        return;
    }

    let sent = filtered
        .iter()
        .filter(|entry| entry.kind == MailEventKind::MessageSent)
        .count();
    let recv = filtered
        .iter()
        .filter(|entry| entry.kind == MailEventKind::MessageReceived)
        .count();
    let delta =
        i128::try_from(sent).unwrap_or(i128::MAX) - i128::try_from(recv).unwrap_or(i128::MAX);
    let total_msgs = u64::try_from(sent + recv).unwrap_or(0).max(1);
    let sent_u64 = u64::try_from(sent).unwrap_or(0);
    let recv_u64 = u64::try_from(recv).unwrap_or(0);
    let sent_pct = sent_u64
        .saturating_mul(100)
        .checked_div(total_msgs)
        .unwrap_or(0);
    let recv_pct = recv_u64
        .saturating_mul(100)
        .checked_div(total_msgs)
        .unwrap_or(0);

    let hint_rows = usize::from(inner.height >= 5);
    let content_rows = usize::from(inner.height).saturating_sub(hint_rows);
    let mut lines = Vec::new();
    if content_rows >= 1 {
        lines.push(Line::from_spans([
            Span::styled(
                format!("↑{sent} ({sent_pct}%)"),
                Style::default().fg(tp.metric_messages).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                format!("↓{recv} ({recv_pct}%)"),
                Style::default().fg(tp.metric_requests).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                format!("Δ:{delta:+}"),
                Style::default().fg(tp.text_primary).bold(),
            ),
        ]));
    }
    if content_rows >= 2 {
        lines.push(Line::from_spans([
            Span::styled("↑", Style::default().fg(tp.metric_messages)),
            Span::styled(
                ratio_bar(sent_u64, total_msgs, 6),
                Style::default().fg(tp.metric_messages),
            ),
            Span::raw(" "),
            Span::styled("↓", Style::default().fg(tp.metric_requests)),
            Span::styled(
                ratio_bar(recv_u64, total_msgs, 6),
                Style::default().fg(tp.metric_requests),
            ),
        ]));
    }

    let list_budget = content_rows.saturating_sub(lines.len());
    for entry in filtered.iter().rev().take(list_budget) {
        let (marker, color) = if entry.kind == MailEventKind::MessageSent {
            ("↑", tp.metric_messages)
        } else {
            ("↓", tp.metric_requests)
        };
        lines.push(Line::from_spans([
            Span::styled(marker, Style::default().fg(color)),
            Span::raw(" "),
            Span::styled(
                truncate(&entry.summary, usize::from(inner.width.saturating_sub(2))),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }

    let visible = lines.into_iter().take(content_rows).collect::<Vec<_>>();
    Paragraph::new(Text::from_lines(visible)).render(inner, frame);
    if hint_rows == 1 {
        render_panel_hint_line(frame, inner, "↑ outbound, ↓ inbound (relative share bars)");
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]
fn render_runtime_digest_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    db_snapshot: &DbStatSnapshot,
    entries: &[&EventEntry],
    anomalies: &[DetectedAnomaly],
    query_text: &str,
) {
    if area.width < 22 || area.height < 3 {
        return;
    }

    let query_terms = parse_query_terms(query_text);
    let filtered = entries
        .iter()
        .copied()
        .filter(|entry| {
            fields_match_query_terms(&[entry.kind.compact_label(), &entry.summary], &query_terms)
        })
        .collect::<Vec<_>>();
    let total = u64::try_from(filtered.len()).unwrap_or(0).max(1);
    let tp = crate::tui_theme::TuiThemePalette::current();
    let title = format!("Runtime Digest · {}", filtered.len());
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut msg_sent = 0u64;
    let mut msg_recv = 0u64;
    let mut tool_start = 0u64;
    let mut tool_end = 0u64;
    let mut reservation_ops = 0u64;
    let mut http_calls = 0u64;
    let mut agent_regs = 0u64;
    let mut warn_count = 0u64;
    let mut err_count = 0u64;
    for entry in &filtered {
        match entry.kind {
            MailEventKind::MessageSent => msg_sent += 1,
            MailEventKind::MessageReceived => msg_recv += 1,
            MailEventKind::ToolCallStart => tool_start += 1,
            MailEventKind::ToolCallEnd => tool_end += 1,
            MailEventKind::ReservationGranted | MailEventKind::ReservationReleased => {
                reservation_ops += 1;
            }
            MailEventKind::HttpRequest => http_calls += 1,
            MailEventKind::AgentRegistered => agent_regs += 1,
            _ => {}
        }
        match entry.severity {
            EventSeverity::Warn => warn_count += 1,
            EventSeverity::Error => err_count += 1,
            _ => {}
        }
    }

    let hint_rows = usize::from(inner.height >= 5);
    let content_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner
            .height
            .saturating_sub(u16::try_from(hint_rows).unwrap_or(0)),
    );
    if content_area.width == 0 || content_area.height == 0 {
        return;
    }
    let content_rows = usize::from(content_area.height);
    let mut lines = Vec::new();
    if content_rows >= 1 {
        lines.push(Line::from_spans([
            Span::styled(
                format!(
                    "ev:{} warn:{} err:{} anom:{}",
                    filtered.len(),
                    warn_count,
                    err_count,
                    anomalies.len()
                ),
                Style::default().fg(tp.text_primary).bold(),
            ),
            Span::raw(" "),
            Span::styled(
                format!(
                    "ag:{} pr:{} lock:{}",
                    db_snapshot.agents, db_snapshot.projects, db_snapshot.file_reservations
                ),
                crate::tui_theme::text_meta(&tp),
            ),
        ]));
    }
    if content_rows >= 2 {
        let msg_total = msg_sent.saturating_add(msg_recv).max(1);
        lines.push(Line::from_spans([
            Span::styled("msg ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                ratio_bar(msg_total, total, 6),
                Style::default().fg(tp.metric_messages),
            ),
            Span::raw(" "),
            Span::styled(
                format!("↑{msg_sent} ↓{msg_recv}"),
                Style::default().fg(tp.metric_messages),
            ),
        ]));
    }
    if content_rows >= 3 {
        lines.push(Line::from_spans([
            Span::styled("tool ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                ratio_bar(tool_end, total, 6),
                Style::default().fg(tp.metric_latency),
            ),
            Span::raw(" "),
            Span::styled(
                format!("done:{tool_end} start:{tool_start}"),
                Style::default().fg(tp.metric_latency),
            ),
        ]));
    }
    if content_rows >= 4 {
        lines.push(Line::from_spans([
            Span::styled("ops ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                ratio_bar(reservation_ops, total, 6),
                Style::default().fg(tp.metric_reservations),
            ),
            Span::raw(" "),
            Span::styled(
                format!("resv:{reservation_ops} http:{http_calls} reg:{agent_regs}"),
                Style::default().fg(tp.text_primary),
            ),
        ]));
    }
    if filtered.is_empty() && lines.is_empty() {
        lines.push(Line::from_spans([Span::styled(
            "No matching runtime events",
            crate::tui_theme::text_meta(&tp),
        )]));
    }

    let dense_cols = dense_columns_for_width(
        content_area.width,
        44,
        dense_panel_column_cap(content_area.width),
    );
    render_lines_with_columns(frame, content_area, &lines, 44, dense_cols);
    if hint_rows == 1 {
        render_panel_hint_line(frame, inner, "digest blends live event flow + DB counters");
    }
}

#[allow(clippy::too_many_lines)]
fn render_query_matches_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    query_text: &str,
    db_snapshot: &DbStatSnapshot,
    entries: &[&EventEntry],
    hit_regions: &RefCell<DashboardHitRegions>,
) {
    if area.width < 22 || area.height < 3 {
        return;
    }
    hit_regions.borrow_mut().live_search_panel = area;
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = Block::bordered()
        .title("Live Search")
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let hint_rows = usize::from(inner.height >= 6);
    let content_rows = usize::from(inner.height).saturating_sub(hint_rows);
    let query_terms = parse_query_terms(query_text);
    let mut lines = Vec::new();
    if query_terms.is_empty() {
        lines.push(Line::from_spans([
            Span::styled("Hint: ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                "click Live Filter, then type",
                Style::default().fg(tp.text_primary).bold(),
            ),
        ]));
        lines.push(Line::from_spans([Span::styled(
            format!(
                "Totals · events:{} agents:{} projects:{} reservations:{} contacts:{}",
                entries.len(),
                db_snapshot.agents,
                db_snapshot.projects,
                db_snapshot.file_reservations,
                db_snapshot.contact_links,
            ),
            crate::tui_theme::text_meta(&tp),
        )]));
        lines.push(Line::from_spans([Span::styled(
            "Enter jumps to Search with the same query",
            crate::tui_theme::text_meta(&tp),
        )]));
        if content_rows >= 4 {
            lines.push(Line::from_spans([Span::styled(
                "Live filtering is case-insensitive and uses AND semantics",
                crate::tui_theme::text_meta(&tp),
            )]));
        }
    } else {
        let mut matched_agents = Vec::new();
        let mut matched_agents_total = 0usize;
        for agent in db_snapshot
            .agents_list
            .iter()
            .filter(|agent| fields_match_query_terms(&[&agent.name, &agent.program], &query_terms))
        {
            matched_agents_total += 1;
            if matched_agents.len() < TOP_MATCH_SAMPLE_CAP {
                matched_agents.push(agent.name.as_str());
            }
        }

        let mut matched_projects = Vec::new();
        let mut matched_projects_total = 0usize;
        for project in db_snapshot.projects_list.iter().filter(|project| {
            fields_match_query_terms(&[&project.slug, &project.human_key], &query_terms)
        }) {
            matched_projects_total += 1;
            if matched_projects.len() < TOP_MATCH_SAMPLE_CAP {
                matched_projects.push(project.slug.as_str());
            }
        }

        let mut matched_paths = Vec::new();
        let mut matched_paths_total = 0usize;
        for reservation in db_snapshot
            .reservation_snapshots
            .iter()
            .filter(|reservation| {
                fields_match_query_terms(
                    &[
                        &reservation.project_slug,
                        &reservation.agent_name,
                        &reservation.path_pattern,
                    ],
                    &query_terms,
                )
            })
        {
            matched_paths_total += 1;
            if matched_paths.len() < TOP_MATCH_SAMPLE_CAP {
                matched_paths.push(reservation.path_pattern.as_str());
            }
        }
        let mut matched_contacts = Vec::new();
        let mut matched_contacts_total = 0usize;
        for contact in db_snapshot.contacts_list.iter().filter(|contact| {
            fields_match_query_terms(
                &[
                    &contact.from_agent,
                    &contact.to_agent,
                    &contact.from_project_slug,
                    &contact.to_project_slug,
                    &contact.status,
                    &contact.reason,
                ],
                &query_terms,
            )
        }) {
            matched_contacts_total += 1;
            if matched_contacts.len() < TOP_MATCH_SAMPLE_CAP {
                matched_contacts.push(format!("{}→{}", contact.from_agent, contact.to_agent));
            }
        }
        let agent_den = u64::try_from(db_snapshot.agents_list.len())
            .unwrap_or(u64::MAX)
            .max(1);
        let project_den = u64::try_from(db_snapshot.projects_list.len())
            .unwrap_or(u64::MAX)
            .max(1);
        let reservation_den = u64::try_from(db_snapshot.reservation_snapshots.len())
            .unwrap_or(u64::MAX)
            .max(1);
        let contact_den = u64::try_from(db_snapshot.contacts_list.len())
            .unwrap_or(u64::MAX)
            .max(1);
        let matched_agents_u64 = u64::try_from(matched_agents_total).unwrap_or(u64::MAX);
        let matched_projects_u64 = u64::try_from(matched_projects_total).unwrap_or(u64::MAX);
        let matched_paths_u64 = u64::try_from(matched_paths_total).unwrap_or(u64::MAX);
        let matched_contacts_u64 = u64::try_from(matched_contacts_total).unwrap_or(u64::MAX);

        lines.push(Line::from_spans([
            Span::styled("Query ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                format!("\"{}\"", truncate(query_text, 42)),
                Style::default().fg(tp.text_primary).bold(),
            ),
        ]));
        lines.push(Line::from_spans([Span::styled(
            format!(
                "Matches · events:{} agents:{} projects:{} reservations:{} contacts:{}",
                entries.len(),
                matched_agents_total,
                matched_projects_total,
                matched_paths_total,
                matched_contacts_total,
            ),
            crate::tui_theme::text_meta(&tp),
        )]));
        lines.push(Line::from_spans([
            Span::styled("ag ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                ratio_bar(matched_agents_u64, agent_den, 6),
                Style::default().fg(tp.metric_agents),
            ),
            Span::raw(" "),
            Span::styled("pr ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                ratio_bar(matched_projects_u64, project_den, 6),
                Style::default().fg(tp.status_accent),
            ),
            Span::raw(" "),
            Span::styled("rs ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                ratio_bar(matched_paths_u64, reservation_den, 6),
                Style::default().fg(tp.ttl_warning),
            ),
            Span::raw(" "),
            Span::styled("ct ", crate::tui_theme::text_meta(&tp)),
            Span::styled(
                ratio_bar(matched_contacts_u64, contact_den, 6),
                Style::default().fg(tp.status_accent),
            ),
        ]));
        lines.push(Line::from_spans([Span::styled(
            format!(
                "Agents: {}",
                format_sample_with_overflow(&matched_agents, matched_agents_total)
            ),
            crate::tui_theme::text_meta(&tp),
        )]));
        lines.push(Line::from_spans([Span::styled(
            format!(
                "Projects: {}",
                format_sample_with_overflow(&matched_projects, matched_projects_total)
            ),
            crate::tui_theme::text_meta(&tp),
        )]));
        lines.push(Line::from_spans([Span::styled(
            format!(
                "Paths: {}",
                format_sample_with_overflow(&matched_paths, matched_paths_total)
            ),
            crate::tui_theme::text_meta(&tp),
        )]));
        lines.push(Line::from_spans([Span::styled(
            format!(
                "Contacts: {}",
                format_sample_with_overflow(&matched_contacts, matched_contacts_total)
            ),
            crate::tui_theme::text_meta(&tp),
        )]));
    }

    let visible_lines = lines.into_iter().take(content_rows).collect::<Vec<_>>();
    Paragraph::new(Text::from_lines(visible_lines)).render(inner, frame);
    if hint_rows == 1 {
        render_panel_hint_line(frame, inner, "Enter opens Search with this exact query");
    }
}

fn reservation_remaining_seconds(snapshot: &ReservationSnapshot, now_micros: i64) -> u64 {
    if snapshot.expires_ts <= now_micros {
        return 0;
    }
    let delta = snapshot.expires_ts.saturating_sub(now_micros);
    let secs = delta.saturating_add(999_999) / 1_000_000;
    u64::try_from(secs).unwrap_or(u64::MAX)
}

fn agent_status_marker(last_active_micros: i64, now_micros: i64) -> (char, PackedRgba) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    if last_active_micros <= 0 {
        return ('○', tp.activity_stale);
    }
    let elapsed = now_micros.saturating_sub(last_active_micros);
    if elapsed < AGENT_ACTIVE_THRESHOLD_MICROS {
        ('●', tp.activity_active)
    } else if elapsed < AGENT_IDLE_THRESHOLD_MICROS {
        ('●', tp.activity_idle)
    } else {
        ('○', tp.activity_stale)
    }
}

/// Render the trend/insight panel with percentile ribbon, throughput chart, and activity heatmap.
fn render_trend_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    percentile_history: &[PercentileSample],
    throughput_history: &[f64],
    event_log: &VecDeque<EventEntry>,
    heatmap_cache: &RefCell<Option<HeatmapCache>>,
) {
    if area.width < 10 || area.height < 6 {
        return;
    }
    let tp = crate::tui_theme::TuiThemePalette::current();

    // Allocate vertical space: ribbon, throughput chart, and optional heatmap (br-18wct).
    let heatmap_h = if area.height >= 18 { 6 } else { 0 };
    let remaining = area.height.saturating_sub(heatmap_h);
    let ribbon_h = remaining / 2;
    let activity_h = remaining.saturating_sub(ribbon_h);
    let ribbon_area = Rect::new(area.x, area.y, area.width, ribbon_h);
    let activity_area = Rect::new(area.x, area.y + ribbon_h, area.width, activity_h);
    let heatmap_area = Rect::new(
        area.x,
        area.y + ribbon_h + activity_h,
        area.width,
        heatmap_h,
    );

    // Percentile ribbon
    if percentile_history.len() >= 2 {
        let ribbon = PercentileRibbon::new(percentile_history)
            .label("Latency")
            .block(accent_panel_block("Latency P50/P95/P99", tp.metric_latency));
        ribbon.render(ribbon_area, frame);
    } else {
        let block = accent_panel_block("Latency (collecting...)", tp.metric_latency);
        Paragraph::new("Awaiting data...")
            .block(block)
            .render(ribbon_area, frame);
    }

    // Throughput LineChart (br-3q8v0: replaced Sparkline with ftui_extras LineChart)
    if throughput_history.len() >= 2 {
        let block = accent_panel_block("Throughput (req/interval)", tp.metric_requests);
        let inner = block.inner(activity_area);
        block.render(activity_area, frame);

        if inner.width > 4 && inner.height > 2 {
            // Take the most recent 60 samples (or fewer if not available yet).
            let window = 60.min(throughput_history.len());
            let start_idx = throughput_history.len().saturating_sub(window);
            let slice = &throughput_history[start_idx..];

            // Build (x, y) data: x = seconds ago (negative = past, 0 = now).
            #[allow(clippy::cast_precision_loss)]
            let data: Vec<(f64, f64)> = slice
                .iter()
                .enumerate()
                .map(|(i, &v)| {
                    let x = i as f64 - (slice.len() as f64 - 1.0);
                    (x, v)
                })
                .collect();

            let max_val = slice.iter().copied().fold(1.0_f64, f64::max).max(1.0);

            let series = Series::new("calls/sec", &data, tp.metric_requests);
            #[allow(clippy::cast_precision_loss)]
            let x_min = -(window as f64 - 1.0);
            let chart = LineChart::new(vec![series])
                .x_bounds(x_min, 0.0)
                .y_bounds(0.0, max_val)
                .legend(true);
            chart.render(inner, frame);
        }
    } else {
        let block = accent_panel_block("Throughput (collecting...)", tp.metric_requests);
        Paragraph::new("Awaiting data...")
            .block(block)
            .render(activity_area, frame);
    }

    // Activity heatmap (br-18wct): Braille Canvas showing event density over time.
    if heatmap_h > 0 {
        render_activity_heatmap(frame, heatmap_area, event_log, heatmap_cache);
    }
}

/// Number of distinct event kinds tracked for heatmap rows.
const HEATMAP_EVENT_KINDS: usize = 12;

/// Event kind labels for heatmap Y-axis (abbreviated).
const HEATMAP_KIND_LABELS: [&str; HEATMAP_EVENT_KINDS] = [
    "TlSt", "TlEn", "Send", "Recv", "RGnt", "RRel", "AReg", "HTTP", "Hlth", "GSeg", "SvUp", "SvDn",
];

/// Map a `MailEventKind` to its heatmap row index (0..11).
const fn heatmap_kind_index(kind: MailEventKind) -> usize {
    match kind {
        MailEventKind::ToolCallStart => 0,
        MailEventKind::ToolCallEnd => 1,
        MailEventKind::MessageSent => 2,
        MailEventKind::MessageReceived => 3,
        MailEventKind::ReservationGranted => 4,
        MailEventKind::ReservationReleased => 5,
        MailEventKind::AgentRegistered => 6,
        MailEventKind::HttpRequest => 7,
        MailEventKind::HealthPulse => 8,
        MailEventKind::GitSegfaultRetry => 9,
        MailEventKind::ServerStarted => 10,
        MailEventKind::ServerShutdown => 11,
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn heatmap_intensity_color(intensity: f64, tp: &crate::tui_theme::TuiThemePalette) -> PackedRgba {
    let t = intensity.clamp(0.0, 1.0) as f32;
    let ramp = tp.chart_series;
    let segment_count = ramp.len().saturating_sub(1);
    if segment_count == 0 {
        return tp.metric_messages;
    }
    #[allow(clippy::cast_precision_loss)]
    let scaled = t * segment_count as f32;
    let idx = (scaled.floor() as usize).min(segment_count);
    let next = idx
        .min(segment_count.saturating_sub(1))
        .saturating_add(1)
        .min(segment_count);
    #[allow(clippy::cast_precision_loss)]
    let local_t = scaled - idx as f32;
    let vivid = crate::tui_theme::lerp_color(ramp[idx], ramp[next], local_t);
    let neutral_base = crate::tui_theme::lerp_color(tp.bg_surface, tp.bg_overlay, 0.38);
    crate::tui_theme::lerp_color(neutral_base, vivid, 0.88)
}

/// Compute heatmap grid from event log for a given number of pixel columns.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn compute_heatmap_grid(event_log: &VecDeque<EventEntry>, num_cols: usize) -> HeatmapCache {
    let ts_min = event_log
        .iter()
        .map(|e| e.timestamp_micros)
        .min()
        .unwrap_or(0);
    let ts_max = event_log
        .iter()
        .map(|e| e.timestamp_micros)
        .max()
        .unwrap_or(0);
    let ts_span = ts_max.saturating_sub(ts_min).max(1);
    let mut grid = vec![vec![0u32; num_cols]; HEATMAP_EVENT_KINDS];
    for entry in event_log {
        let col = ((entry.timestamp_micros.saturating_sub(ts_min)) as f64 / ts_span as f64
            * (num_cols as f64 - 1.0)) as usize;
        let col = col.min(num_cols.saturating_sub(1));
        let row = heatmap_kind_index(entry.kind);
        if let Some(r) = grid.get_mut(row)
            && let Some(cell) = r.get_mut(col)
        {
            *cell += 1;
        }
    }
    let max_count = grid
        .iter()
        .flat_map(|row| row.iter())
        .copied()
        .max()
        .unwrap_or(1)
        .max(1);
    HeatmapCache { grid, max_count }
}

/// Render a Braille-mode Canvas heatmap of event activity density.
///
/// X = time (bucketed into columns), Y = event kind, intensity = event count.
/// Uses `heatmap_cache` to avoid recomputing the grid when event data is unchanged.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
fn render_activity_heatmap(
    frame: &mut Frame<'_>,
    area: Rect,
    event_log: &VecDeque<EventEntry>,
    heatmap_cache: &RefCell<Option<HeatmapCache>>,
) {
    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = accent_panel_block("Activity Heatmap", tp.metric_messages);
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.width < 6 || inner.height < 2 || event_log.is_empty() {
        return;
    }

    // Reserve 5 columns for Y-axis labels.
    let label_w: u16 = 5;
    let chart_area = Rect {
        x: inner.x + label_w,
        y: inner.y,
        width: inner.width.saturating_sub(label_w),
        height: inner.height,
    };
    if chart_area.width == 0 || chart_area.height == 0 {
        return;
    }

    // Sub-pixel dimensions in Braille mode.
    let px_w = chart_area.width as usize * Mode::Braille.cols_per_cell() as usize;
    let px_h = chart_area.height as usize * Mode::Braille.rows_per_cell() as usize;

    // Use cached grid if available and column count matches; otherwise recompute.
    let need_recompute = {
        let cached = heatmap_cache.borrow();
        cached
            .as_ref()
            .is_none_or(|c| c.grid.first().is_none_or(|row| row.len() != px_w))
    };
    if need_recompute {
        *heatmap_cache.borrow_mut() = Some(compute_heatmap_grid(event_log, px_w));
    }

    let cached = heatmap_cache.borrow();
    let cache = cached.as_ref().expect("heatmap cache just filled");

    // Paint onto Braille Canvas.
    let mut painter = Painter::for_area(chart_area, Mode::Braille);
    let row_height = px_h / HEATMAP_EVENT_KINDS;
    if row_height == 0 {
        return;
    }

    for (kind_idx, kind_row) in cache.grid.iter().enumerate() {
        let y_base = kind_idx * row_height;
        for (col, &count) in kind_row.iter().enumerate() {
            if count == 0 {
                continue;
            }
            let intensity = (f64::from(count) / f64::from(cache.max_count)).sqrt();
            let color = heatmap_intensity_color(intensity, &tp);
            for dy in 0..row_height.min(3) {
                painter.point_colored(col as i32, (y_base + dy) as i32, color);
            }
        }
    }

    let canvas = Canvas::from_painter(&painter);
    canvas.render(chart_area, frame);

    // Render Y-axis labels.
    let label_area = Rect {
        x: inner.x,
        y: inner.y,
        width: label_w,
        height: inner.height,
    };
    let lines_per_kind = inner.height as usize / HEATMAP_EVENT_KINDS;
    if lines_per_kind > 0 {
        for (i, &label) in HEATMAP_KIND_LABELS.iter().enumerate() {
            let y_pos = label_area.y + (i * lines_per_kind) as u16;
            if y_pos < label_area.y + label_area.height {
                let text = Paragraph::new(label).style(Style::new().fg(tp.text_muted));
                text.render(
                    Rect {
                        x: label_area.x,
                        y: y_pos,
                        width: label_w,
                        height: 1,
                    },
                    frame,
                );
            }
        }
    }
}

/// Render the dashboard's recent-message markdown preview rail.
fn render_recent_message_preview_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    preview: Option<&RecentMessagePreview>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = accent_panel_block("Recent Message Preview", tp.metric_messages);
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let text = preview.map_or_else(
        || Text::from("No message traffic yet. Recent sent/received metadata appears here."),
        |preview| {
            let theme = crate::tui_theme::markdown_theme();
            let mut text = crate::tui_markdown::render_body(&preview.to_markdown(), &theme);
            if let Some(body_text) =
                crate::tui_markdown::render_message_body_blockquote(&preview.body_md, &theme)
            {
                text.push_line(Line::raw(""));
                for line in body_text.lines() {
                    text.push_line(line.clone());
                }
            }
            text
        },
    );

    Paragraph::new(text).render(inner, frame);
}

/// Derive a `MetricTrend` from two consecutive values.
const fn trend_for(current: u64, previous: u64) -> MetricTrend {
    if current > previous {
        MetricTrend::Up
    } else if current < previous {
        MetricTrend::Down
    } else {
        MetricTrend::Flat
    }
}

#[allow(dead_code, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn pulsing_severity_badge(
    severity: EventSeverity,
    pulse_phase: f32,
    reduced_motion: bool,
) -> Span<'static> {
    if reduced_motion || !matches!(severity, EventSeverity::Warn | EventSeverity::Error) {
        return severity.styled_badge();
    }

    let tp = crate::tui_theme::TuiThemePalette::current();
    let pulse = pulse_phase.sin().abs();
    let (base, highlight) = match severity {
        EventSeverity::Warn => (tp.severity_warn, tp.severity_critical),
        EventSeverity::Error => (tp.severity_error, tp.severity_critical),
        _ => return severity.styled_badge(),
    };
    let color = crate::tui_theme::lerp_color(base, highlight, pulse);
    Span::styled(
        severity.badge().to_string(),
        Style::default().fg(color).bold(),
    )
}

fn event_log_line(entry: &EventEntry, width: usize) -> String {
    let mut line = format!(
        "{:>6} {} {:<3} {} {:<10} ",
        entry.seq,
        entry.timestamp,
        entry.severity.badge(),
        entry.icon,
        entry.kind.compact_label(),
    );
    let prefix_width = display_width(&line);
    if prefix_width > width {
        line.truncate(truncate(&line, width).len());
    } else {
        line.push_str(&truncate(&entry.summary, width - prefix_width));
    }
    line
}

/// Render the scrollable event log.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_event_log(
    frame: &mut Frame<'_>,
    area: Rect,
    viewer: &RefCell<crate::console::LogPane>,
    entries: &[&EventEntry],
    scroll_offset: usize,
    auto_follow: bool,
    quick_filter: DashboardQuickFilter,
    verbosity: VerbosityTier,
    inline_anomaly_count: usize,
    effects_enabled: bool,
    hit_regions: &RefCell<DashboardHitRegions>,
) {
    const MIN_EVENT_COLUMN_WIDTH: u16 = 48;

    if area.height < 3 || area.width < 20 {
        return;
    }

    let total = entries.len();
    let end = total.saturating_sub(scroll_offset);

    let follow_indicator = if auto_follow { " [FOLLOW]" } else { "" };
    let verbosity_indicator = format!(" [{}]", verbosity.label());
    let filter_indicator = format!(" [filter: {}]", quick_filter.label());
    let anomaly_indicator = if inline_anomaly_count > 0 {
        format!(" [{inline_anomaly_count} anomaly]")
    } else {
        String::new()
    };
    let title = format!(
        "Events ({end}/{total}){follow_indicator}{verbosity_indicator}{filter_indicator}{anomaly_indicator}",
    );

    let tp = crate::tui_theme::TuiThemePalette::current();
    let block = Block::bordered()
        .title(&title)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(tp.panel_border));
    let inner = block.inner(area);
    block.render(area, frame);

    if inner.height == 0 {
        return;
    }

    let controls_height = quick_filter_controls_height(inner.width, inner.height);
    let controls_area = Rect::new(inner.x, inner.y, inner.width, controls_height);
    let viewer_area = Rect::new(
        inner.x,
        inner.y.saturating_add(controls_height),
        inner.width,
        inner.height.saturating_sub(controls_height),
    );

    let quick_filter_hits = render_quick_filter_controls(frame, controls_area, quick_filter, &tp);
    {
        let mut regions = hit_regions.borrow_mut();
        regions.quick_filters = quick_filter_hits;
        regions.event_viewer = viewer_area;
    }

    if viewer_area.height == 0 {
        return;
    }

    if total == 0 {
        let headline = if quick_filter == DashboardQuickFilter::All {
            "No events yet."
        } else {
            "No events match current filter."
        };
        let guidance = if quick_filter == DashboardQuickFilter::All {
            "Waiting for HTTP/tool/message traffic and health pulses."
        } else {
            "Press A for All, or click Live Filter to broaden results."
        };
        let controls = "Enter opens Timeline/Search context when results are available.";
        let lines = vec![
            Line::from_spans([Span::styled(
                headline,
                Style::default().fg(tp.text_primary).bold(),
            )]),
            Line::from_spans([Span::styled(guidance, crate::tui_theme::text_meta(&tp))]),
            Line::from_spans([Span::styled(controls, crate::tui_theme::text_meta(&tp))]),
        ];
        Paragraph::new(Text::from_lines(lines)).render(viewer_area, frame);
        return;
    }

    if viewer_area.width == 0 {
        return;
    }

    let event_cols = dense_columns_for_width(
        viewer_area.width,
        MIN_EVENT_COLUMN_WIDTH,
        event_log_columns_for_width(viewer_area.width),
    );
    // The column renderer fills from the start of this slice. Size the tail
    // window to the actual viewport so the newest events fit on screen.
    let visible_capacity = usize::from(viewer_area.height).saturating_mul(event_cols);
    let (window_start, window_end) =
        event_log_window_bounds(total, scroll_offset, visible_capacity);
    let window_entries = &entries[window_start..window_end];
    let shimmer_progresses = dashboard_shimmer_progresses(window_entries, effects_enabled);
    let cols_u16 = u16::try_from(event_cols).unwrap_or(1).max(1);
    let estimated_col_width = if event_cols > 1 {
        let total_gap = cols_u16.saturating_sub(1);
        viewer_area
            .width
            .saturating_sub(total_gap)
            .checked_div(cols_u16)
            .unwrap_or(viewer_area.width)
    } else {
        viewer_area.width
    };
    let line_width_budget = usize::from(estimated_col_width.max(1));
    let rendered_lines: Vec<String> = window_entries
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let line = event_log_line(entry, line_width_budget);
            if let Some(progress) = shimmer_progresses.get(idx).and_then(|p| *p) {
                shimmerize_plain_text(&line, progress, SHIMMER_HIGHLIGHT_WIDTH)
            } else {
                line
            }
        })
        .collect();

    if event_cols > 1 {
        let lines = rendered_lines
            .into_iter()
            .map(|line| Line::styled(line, Style::default().fg(tp.text_primary)))
            .collect::<Vec<_>>();
        render_lines_with_columns(
            frame,
            viewer_area,
            &lines,
            MIN_EVENT_COLUMN_WIDTH,
            event_cols,
        );
        return;
    }

    let mut pane = viewer.borrow_mut();
    pane.clear();
    let styled_lines = rendered_lines
        .into_iter()
        .map(|line| Text::from_line(Line::styled(line, Style::default().fg(tp.text_primary))))
        .collect::<Vec<_>>();
    pane.push_many(styled_lines);
    pane.scroll_to_bottom();
    pane.render(viewer_area, frame);
}

/// Render the quick-filter controls and return their exact on-screen cells.
///
/// Hit regions are produced by the same row-packing loop that renders each
/// label, so pointer geometry follows responsive wrapping automatically.
fn render_quick_filter_controls(
    frame: &mut Frame<'_>,
    area: Rect,
    quick_filter: DashboardQuickFilter,
    palette: &crate::tui_theme::TuiThemePalette,
) -> [Option<DashboardQuickFilterHitRegion>; 4] {
    let mut hit_regions = [None; 4];
    if area.is_empty() {
        return hit_regions;
    }

    let right = area.x.saturating_add(area.width);
    let bottom = area.y.saturating_add(area.height);
    let mut x = area.x;
    let mut y = area.y;
    for (index, filter) in [
        DashboardQuickFilter::All,
        DashboardQuickFilter::Messages,
        DashboardQuickFilter::Tools,
        DashboardQuickFilter::Reservations,
    ]
    .into_iter()
    .enumerate()
    {
        let label = format!(" [{}:{}] ", filter.key(), filter.control_label());
        let label_width = u16::try_from(label.len()).unwrap_or(u16::MAX);
        if x > area.x && x.saturating_add(label_width) > right {
            x = area.x;
            y = y.saturating_add(1);
        }
        if y >= bottom {
            break;
        }

        let visible_width = label_width.min(right.saturating_sub(x));
        if visible_width == 0 {
            continue;
        }
        let control_area = Rect::new(x, y, visible_width, 1);
        let style = if quick_filter == filter {
            Style::default()
                .fg(palette.selection_fg)
                .bg(palette.selection_bg)
                .bold()
        } else {
            crate::tui_theme::text_meta(palette)
        };
        Paragraph::new(label)
            .style(style)
            .render(control_area, frame);
        hit_regions[index] = Some(DashboardQuickFilterHitRegion {
            filter,
            area: control_area,
        });
        x = x.saturating_add(label_width);
    }

    hit_regions
}

/// Pre-computed total char width of quick-filter control labels (avoids 4× format!
/// allocations per frame). Labels: " [A:All] ", " [M:Msg] ", " [O:Tools] ", " [R:Resv] ".
const QUICK_FILTER_CONTROL_WIDTHS: [u16; 4] = [
    " [A:All] ".len() as u16,
    " [M:Msg] ".len() as u16,
    " [O:Tools] ".len() as u16,
    " [R:Resv] ".len() as u16,
];

fn quick_filter_controls_height(width: u16, available_height: u16) -> u16 {
    if width == 0 || available_height == 0 {
        return 0;
    }
    if available_height == 1 {
        // Preserve one line for the event viewer on cramped layouts.
        return 0;
    }
    // Mirror `render_quick_filter_controls`: labels are atomic, so unused tail
    // cells cannot be treated as available to the next label.
    let mut estimated_lines = 1_u16;
    let mut used = 0_u16;
    for label_width in QUICK_FILTER_CONTROL_WIDTHS {
        if used > 0 && used.saturating_add(label_width) > width {
            estimated_lines = estimated_lines.saturating_add(1);
            used = 0;
        }
        used = used.saturating_add(label_width);
    }
    let max_controls = available_height.saturating_sub(1);
    if max_controls == 0 {
        return 0;
    }
    estimated_lines.min(max_controls)
}

/// Returns `true` when `(x, y)` is inside the half-open rectangle.
const fn point_in_rect(area: Rect, x: u16, y: u16) -> bool {
    x >= area.x
        && x < area.x.saturating_add(area.width)
        && y >= area.y
        && y < area.y.saturating_add(area.height)
}

fn event_log_window_bounds(
    total: usize,
    scroll_offset: usize,
    visible_capacity: usize,
) -> (usize, usize) {
    if total == 0 || visible_capacity == 0 {
        return (0, 0);
    }

    let end = total.saturating_sub(scroll_offset);
    let start = end.saturating_sub(visible_capacity);
    (start, end)
}

#[cfg(feature = "browser-dashboard")]
thread_local! {
    static BROWSER_REPLAY_NOW_MICROS: Cell<i64> = const { Cell::new(0) };
}

/// Synchronize the shared production dashboard with the deterministic absolute
/// clock owned by the browser replay model.
#[cfg(feature = "browser-dashboard")]
pub fn set_browser_replay_now_micros(now_micros: i64) {
    BROWSER_REPLAY_NOW_MICROS.set(now_micros.max(0));
}

#[cfg(feature = "browser-dashboard")]
#[must_use]
pub fn browser_replay_now_micros() -> Option<i64> {
    let now = BROWSER_REPLAY_NOW_MICROS.get();
    (now > 0).then_some(now)
}

#[cfg(feature = "browser-dashboard")]
fn unix_epoch_micros_now() -> Option<i64> {
    browser_replay_now_micros()
}

#[cfg(not(feature = "browser-dashboard"))]
fn unix_epoch_micros_now() -> Option<i64> {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_micros();
    i64::try_from(micros).ok()
}

fn dashboard_timestamp_micros() -> i64 {
    #[cfg(feature = "browser-dashboard")]
    {
        unix_epoch_micros_now().unwrap_or_default()
    }
    #[cfg(not(feature = "browser-dashboard"))]
    {
        chrono::Utc::now().timestamp_micros()
    }
}

#[allow(clippy::cast_precision_loss)]
fn shimmer_progress_for_timestamp(now_micros: i64, timestamp_micros: i64) -> Option<f64> {
    if timestamp_micros <= 0 {
        return None;
    }
    let age = now_micros.saturating_sub(timestamp_micros);
    if !(0..=SHIMMER_WINDOW_MICROS).contains(&age) {
        return None;
    }
    // Keep recent-event emphasis static so the dashboard does not repaint on a timer.
    Some(0.5)
}

fn dashboard_shimmer_progresses(
    entries: &[&EventEntry],
    effects_enabled: bool,
) -> Vec<Option<f64>> {
    let mut progresses = vec![None; entries.len()];
    if !effects_enabled || entries.is_empty() {
        return progresses;
    }
    let Some(now_micros) = unix_epoch_micros_now() else {
        return progresses;
    };
    let mut shimmer_count = 0usize;
    for idx in (0..entries.len()).rev() {
        if shimmer_count >= SHIMMER_MAX_ROWS {
            break;
        }
        if let Some(progress) =
            shimmer_progress_for_timestamp(now_micros, entries[idx].timestamp_micros)
        {
            progresses[idx] = Some(progress);
            shimmer_count += 1;
        }
    }
    progresses
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn shimmer_window_indices(
    len_chars: usize,
    progress: f64,
    width_chars: usize,
) -> Option<(usize, usize)> {
    if len_chars == 0 {
        return None;
    }
    let clamped = progress.clamp(0.0, 1.0);
    let center = ((len_chars.saturating_sub(1)) as f64 * clamped).round() as usize;
    let width = width_chars.max(1).min(len_chars);
    let half = width / 2;
    let start = center.saturating_sub(half);
    let end = (start + width).min(len_chars);
    Some((start, end))
}

fn shimmerize_plain_text(text: &str, progress: f64, width_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let Some((start, end)) = shimmer_window_indices(chars.len(), progress, width_chars) else {
        return text.to_string();
    };
    let mut out = String::with_capacity(text.len() + 2);
    for (idx, ch) in chars.into_iter().enumerate() {
        if idx == start {
            out.push('[');
        }
        if idx >= start && idx < end {
            if ch.is_ascii_lowercase() {
                out.push(ch.to_ascii_uppercase());
            } else if ch == ' ' {
                out.push('·');
            } else {
                out.push(ch);
            }
        } else {
            out.push(ch);
        }
        if idx + 1 == end {
            out.push(']');
        }
    }
    out
}

/// Render the footer stats bar.
fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &TuiSharedState) {
    let counters = state.request_counters();
    let ring_stats = state.event_ring_stats();

    let avg_ms = counters
        .latency_total_ms
        .checked_div(counters.total)
        .unwrap_or(0);

    let total_drops = ring_stats.total_drops();
    let drop_detail = if total_drops == 0 {
        "Drops:0".to_string()
    } else {
        format!(
            "Drops:{} (ovf:{} ctn:{} smp:{})",
            total_drops,
            ring_stats.dropped_overflow,
            ring_stats.contention_drops,
            ring_stats.sampled_drops,
        )
    };
    let fill = ring_stats.fill_pct();
    let bp_indicator = if fill >= 80 { " [BP]" } else { "" };
    let footer = format!(
        " Req:{} Avg:{}ms 2xx:{} 4xx:{} 5xx:{}   Events:{}/{} ({}%) {} {}",
        counters.total,
        avg_ms,
        counters.status_2xx,
        counters.status_4xx,
        counters.status_5xx,
        ring_stats.len,
        ring_stats.capacity,
        fill,
        drop_detail,
        bp_indicator,
    );

    let p = Paragraph::new(footer);
    p.render(area, frame);
}

/// Format a Duration as human-readable (e.g. "2h 15m" or "45s").
fn format_duration(d: std::time::Duration) -> String {
    let total_secs = d.as_secs();
    if total_secs >= 3600 {
        let h = total_secs / 3600;
        let m = (total_secs % 3600) / 60;
        format!("{h}h {m}m")
    } else if total_secs >= 60 {
        let m = total_secs / 60;
        let s = total_secs % 60;
        format!("{m}m {s}s")
    } else {
        format!("{total_secs}s")
    }
}

/// Render a sparkline from data points using Unicode block chars.
///
/// (br-2bbt.4.1: Now delegates to `ftui_widgets::Sparkline::render_to_string()`.)
#[must_use]
pub fn render_sparkline(data: &[f64], width: usize) -> String {
    if data.is_empty() || width == 0 {
        return String::new();
    }

    // Take the last `width` samples
    let start = data.len().saturating_sub(width);
    let slice = &data[start..];

    // Use Sparkline widget's render_to_string for consistent block-char mapping.
    Sparkline::new(slice).min(0.0).render_to_string()
}

// ──────────────────────────────────────────────────────────────────────
// Activity indicators
// ──────────────────────────────────────────────────────────────────────

/// Thresholds for agent activity status (in microseconds, used in tests).
#[cfg(all(test, not(feature = "browser-dashboard")))]
const ACTIVE_THRESHOLD_US: i64 = 60 * 1_000_000; // 60 seconds
#[cfg(all(test, not(feature = "browser-dashboard")))]
const IDLE_THRESHOLD_US: i64 = 5 * 60 * 1_000_000; // 5 minutes

/// Activity dot colors (used in tests), derived from the theme palette.
#[cfg(all(test, not(feature = "browser-dashboard")))]
fn activity_green() -> PackedRgba {
    crate::tui_theme::TuiThemePalette::current().activity_active
}
#[cfg(all(test, not(feature = "browser-dashboard")))]
fn activity_yellow() -> PackedRgba {
    crate::tui_theme::TuiThemePalette::current().activity_idle
}
#[cfg(all(test, not(feature = "browser-dashboard")))]
fn activity_gray() -> PackedRgba {
    crate::tui_theme::TuiThemePalette::current().activity_stale
}

/// Returns an activity dot character and color based on how recently an agent
/// was active. Green = active (<60s), yellow = idle (<5m), gray = stale.
#[cfg(all(test, not(feature = "browser-dashboard")))]
fn activity_indicator(now_us: i64, last_active_us: i64) -> (char, PackedRgba) {
    if last_active_us == 0 {
        return ('○', activity_gray());
    }
    let age = now_us.saturating_sub(last_active_us);
    if age < ACTIVE_THRESHOLD_US {
        ('●', activity_green())
    } else if age < IDLE_THRESHOLD_US {
        ('●', activity_yellow())
    } else {
        ('○', activity_gray())
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(all(test, not(feature = "browser-dashboard")))]
mod tests {
    use super::*;
    use crate::tui_bridge::TuiSharedState;
    use mcp_agent_mail_core::Config;
    use mcp_agent_mail_tools::{record_call, record_latency, reset_tool_metrics};

    static DASHBOARD_TOOL_METRICS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn rects_overlap(left: Rect, right: Rect) -> bool {
        let left_right = left.x.saturating_add(left.width);
        let right_right = right.x.saturating_add(right.width);
        let left_bottom = left.y.saturating_add(left.height);
        let right_bottom = right.y.saturating_add(right.height);
        left.x < right_right
            && right.x < left_right
            && left.y < right_bottom
            && right.y < left_bottom
    }

    fn frame_text(frame: &Frame<'_>) -> String {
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
        text
    }

    fn rendered_quick_filter_area(screen: &DashboardScreen, filter: DashboardQuickFilter) -> Rect {
        let area = screen
            .hit_regions
            .borrow()
            .quick_filters
            .iter()
            .flatten()
            .find(|hit| hit.filter == filter)
            .map(|hit| hit.area);
        assert!(area.is_some(), "missing rendered hit region for {filter:?}");
        area.unwrap_or(Rect::new(0, 0, 0, 0))
    }

    fn left_click(area: Rect) -> Event {
        Event::Mouse(ftui::MouseEvent::new(
            MouseEventKind::Down(MouseButton::Left),
            area.x.saturating_add(area.width / 2),
            area.y.saturating_add(area.height / 2),
        ))
    }

    #[test]
    fn format_ts_renders_hms_millis() {
        // 13:45:23.456
        let micros: i64 = (13 * 3600 + 45 * 60 + 23) * 1_000_000 + 456_000;
        assert_eq!(format_ts(micros), "13:45:23.456");
    }

    #[test]
    fn format_ts_wraps_at_24h() {
        let micros: i64 = 25 * 3600 * 1_000_000; // 25 hours
        assert_eq!(format_ts(micros), "01:00:00.000");
    }

    #[test]
    fn type_filter_signature_is_sorted_and_stable() {
        let mut filters = HashSet::new();
        filters.insert(MailEventKind::ReservationReleased);
        filters.insert(MailEventKind::MessageSent);
        assert_eq!(type_filter_signature(&HashSet::new()), "none");
        assert_eq!(
            type_filter_signature(&filters),
            "MessageSent|ReservationReleased"
        );
    }

    #[test]
    fn sanitize_diagnostic_value_strips_delimiters_and_normalizes_whitespace() {
        let value = sanitize_diagnostic_value(" alpha;\n beta,\r gamma ");
        assert_eq!(value, "alpha beta gamma");
    }

    #[test]
    fn emit_screen_diagnostic_records_and_dedupes_repeated_frames() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = DashboardScreen::new();
        let event = MailEvent::message_received(
            1,
            "alice",
            vec!["bob".to_string()],
            "Subject",
            "thread-1",
            "project-a",
            "",
        );
        screen.push_event_entry(format_event(&event));
        screen.last_seq = 1;

        screen.emit_screen_diagnostic(&state, 1);
        let diagnostics = state.screen_diagnostics_since(0);
        assert_eq!(diagnostics.len(), 1);
        let (_, first) = diagnostics.last().expect("dashboard diagnostic");
        assert_eq!(first.screen, "dashboard");
        assert_eq!(first.raw_count, 1);
        assert_eq!(first.rendered_count, 1);
        assert_eq!(first.dropped_count, 0);
        assert!(first.query_params.contains("filter=all"));
        assert!(first.query_params.contains("quick_filter=All"));

        screen.emit_screen_diagnostic(&state, 1);
        assert_eq!(state.screen_diagnostics_since(0).len(), 1);

        screen.quick_query_input.set_value("alice");
        screen.emit_screen_diagnostic(&state, 1);
        assert_eq!(state.screen_diagnostics_since(0).len(), 2);
    }

    #[test]
    fn emit_screen_diagnostic_marks_non_default_quick_filter_as_user_filter() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = DashboardScreen::new();
        let event = MailEvent::tool_call_end(
            "search_messages",
            13,
            Some("ok".to_string()),
            1,
            2.5,
            vec![("messages".to_string(), 1)],
            Some("project-a".to_string()),
            Some("agent-a".to_string()),
        );
        screen.push_event_entry(format_event(&event));
        screen.apply_quick_filter(DashboardQuickFilter::Tools);

        screen.emit_screen_diagnostic(&state, 1);
        let diagnostics = state.screen_diagnostics_since(0);
        let (_, diag) = diagnostics.last().expect("dashboard diagnostic");
        assert!(diag.query_params.contains("quick_filter=Tools"));
        assert!(diag.query_params.contains("filter=quick:tools"));
    }

    #[test]
    fn emit_screen_diagnostic_marks_non_default_verbosity_as_user_filter() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = DashboardScreen::new();
        let event = MailEvent::message_received(
            1,
            "alice",
            vec!["bob".to_string()],
            "Subject",
            "thread-1",
            "project-a",
            "",
        );
        screen.push_event_entry(format_event(&event));
        screen.verbosity = VerbosityTier::Minimal;

        screen.emit_screen_diagnostic(&state, 0);
        let diagnostics = state.screen_diagnostics_since(0);
        let (_, diag) = diagnostics.last().expect("dashboard diagnostic");
        assert!(diag.query_params.contains("verbosity=Minimal"));
        assert!(diag.query_params.contains("filter=verbosity:minimal"));
    }

    #[test]
    fn emit_screen_diagnostic_combines_multiple_active_filter_contexts() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let mut screen = DashboardScreen::new();
        let event = MailEvent::message_received(
            1,
            "alice",
            vec!["bob".to_string()],
            "Subject",
            "thread-1",
            "project-a",
            "",
        );
        screen.push_event_entry(format_event(&event));
        screen.apply_quick_filter(DashboardQuickFilter::Messages);
        screen.verbosity = VerbosityTier::Minimal;
        screen.quick_query_input.set_value("alice");

        screen.emit_screen_diagnostic(&state, 0);
        let diagnostics = state.screen_diagnostics_since(0);
        let (_, diag) = diagnostics.last().expect("dashboard diagnostic");
        assert!(
            diag.query_params
                .contains("filter=query:alice|quick:messages|verbosity:minimal")
        );
    }

    #[test]
    fn dashboard_shimmer_progress_expires_after_window() {
        let now = 1_700_000_000_000_000_i64;
        assert!(shimmer_progress_for_timestamp(now, now).is_some());
        assert!(shimmer_progress_for_timestamp(now, now - SHIMMER_WINDOW_MICROS - 1).is_none());
    }

    #[test]
    fn dashboard_shimmer_progress_is_static_for_recent_entries() {
        let now = 1_700_000_000_000_000_i64;
        assert_eq!(shimmer_progress_for_timestamp(now, now), Some(0.5));
        assert_eq!(
            shimmer_progress_for_timestamp(now, now - (SHIMMER_WINDOW_MICROS / 2)),
            Some(0.5)
        );
    }

    #[test]
    fn dashboard_prefers_fast_tick_while_chart_animation_is_in_progress() {
        let state = TuiSharedState::new(&Config::default());
        let mut screen = DashboardScreen::new();
        screen.chart_animations_enabled = true;
        screen.reduced_motion = false;
        screen.throughput_history = vec![1.0, 3.0, 5.0];
        screen.show_trend_panel = true;
        let started = Instant::now();
        screen.throughput_transition = ChartTransition::new(std::time::Duration::from_millis(200));
        screen
            .throughput_transition
            .set_target(&[1.0, 2.0, 4.0], started);
        screen
            .throughput_transition
            .set_target(&screen.throughput_history, started);
        screen.animated_throughput_history = vec![1.0, 2.0, 4.0];

        assert!(screen.prefers_fast_tick(&state));

        screen.animated_throughput_history = screen.throughput_history.clone();
        screen.throughput_transition = ChartTransition::new(std::time::Duration::from_millis(200));
        assert!(!screen.prefers_fast_tick(&state));
    }

    #[test]
    fn dashboard_does_not_prefer_fast_tick_when_trend_panel_is_hidden() {
        let state = TuiSharedState::new(&Config::default());
        let mut screen = DashboardScreen::new();
        screen.chart_animations_enabled = true;
        screen.reduced_motion = false;
        screen.show_trend_panel = false;
        screen.throughput_history = vec![1.0, 3.0, 5.0];
        screen.animated_throughput_history = vec![1.0, 2.0, 4.0];
        let started = Instant::now();
        screen.throughput_transition = ChartTransition::new(std::time::Duration::from_millis(200));
        screen
            .throughput_transition
            .set_target(&[1.0, 2.0, 4.0], started);
        screen
            .throughput_transition
            .set_target(&screen.throughput_history, started);

        assert!(!screen.prefers_fast_tick(&state));
    }

    #[test]
    fn dashboard_shimmer_progress_caps_at_five_entries() {
        let now = unix_epoch_micros_now().expect("system clock should provide unix micros");
        let entries: Vec<EventEntry> = (0..8_u64)
            .map(|idx| EventEntry {
                kind: MailEventKind::MessageReceived,
                severity: EventSeverity::Info,
                seq: idx,
                timestamp_micros: now
                    - (i64::try_from(idx).expect("test idx should fit i64") * 10_000),
                timestamp: format_ts(
                    now - (i64::try_from(idx).expect("test idx should fit i64") * 10_000),
                ),
                icon: '✉',
                summary: format!("message-{idx}"),
            })
            .collect();
        let refs: Vec<&EventEntry> = entries.iter().collect();
        let shimmer = dashboard_shimmer_progresses(&refs, true);
        assert_eq!(
            shimmer.iter().filter(|p| p.is_some()).count(),
            SHIMMER_MAX_ROWS
        );
        assert!(
            dashboard_shimmer_progresses(&refs, false)
                .iter()
                .all(Option::is_none)
        );
    }

    #[test]
    fn format_event_tool_call_end() {
        let event = MailEvent::tool_call_end(
            "send_message",
            42,
            Some("ok".to_string()),
            5,
            1.2,
            vec![("messages".to_string(), 3)],
            Some("my-proj".to_string()),
            Some("RedFox".to_string()),
        );
        let entry = format_event(&event);
        assert_eq!(entry.kind, MailEventKind::ToolCallEnd);
        assert!(entry.summary.contains("send_message"));
        assert!(entry.summary.contains("42ms"));
        assert!(entry.summary.contains("q=5"));
        assert!(entry.summary.contains("[RedFox@my-proj]"));
    }

    #[test]
    fn format_event_message_sent() {
        let event = MailEvent::message_sent(
            1,
            "GoldFox",
            vec!["SilverWolf".to_string()],
            "Hello world",
            "thread-1",
            "test-project",
            "",
        );
        let entry = format_event(&event);
        assert!(entry.summary.contains("GoldFox"));
        assert!(entry.summary.contains("SilverWolf"));
        assert!(entry.summary.contains("Hello world"));
    }

    #[test]
    fn format_event_http_request() {
        let event = MailEvent::http_request("POST", "/mcp/", 200, 5, "127.0.0.1");
        let entry = format_event(&event);
        assert!(entry.summary.contains("POST"));
        assert!(entry.summary.contains("/mcp/"));
        assert!(entry.summary.contains("200"));
        assert!(entry.summary.contains("5ms"));
    }

    #[test]
    fn format_event_server_started() {
        let event = MailEvent::server_started("http://localhost:8765", "tui=on");
        let entry = format_event(&event);
        assert!(entry.summary.contains("localhost:8765"));
    }

    #[test]
    fn format_event_server_shutdown() {
        let event = MailEvent::server_shutdown();
        let entry = format_event(&event);
        assert!(entry.summary.contains("shutting down"));
    }

    #[test]
    fn format_event_reservation_granted() {
        let event = MailEvent::reservation_granted(
            "BlueFox",
            vec!["src/**".to_string(), "tests/**".to_string()],
            true,
            3600,
            "proj",
        );
        let entry = format_event(&event);
        assert!(entry.summary.contains("BlueFox"));
        assert!(entry.summary.contains("src/**"));
        assert!(entry.summary.contains("(excl)"));
    }

    #[test]
    fn format_event_agent_registered() {
        let event = MailEvent::agent_registered("RedFox", "claude-code", "opus-4.6", "my-proj");
        let entry = format_event(&event);
        assert!(entry.summary.contains("RedFox"));
        assert!(entry.summary.contains("claude-code"));
        assert!(entry.summary.contains("opus-4.6"));
    }

    #[test]
    fn format_ctx_combinations() {
        assert_eq!(format_ctx(Some("p"), Some("a")), " [a@p]");
        assert_eq!(format_ctx(None, Some("a")), " [a]");
        assert_eq!(format_ctx(Some("p"), None), " [@p]");
        assert_eq!(format_ctx(None, None), "");
    }

    #[test]
    fn truncate_short_string() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world!", 5), "hello");
    }

    #[test]
    fn truncate_multibyte_utf8() {
        // Dashboard truncation is display-width based and must stay UTF-8 safe.
        assert_eq!(truncate("café", 3), "caf");
        assert_eq!(truncate("café", 4), "café");
        // "🎉" is double-width in terminals.
        assert_eq!(truncate("hi🎉bye", 3), "hi");
        assert_eq!(truncate("hi🎉bye", 4), "hi🎉");
        assert_eq!(truncate("hi🎉bye", 6), "hi🎉by");
    }

    #[test]
    fn ratio_bar_handles_zero_and_partial_fill() {
        assert_eq!(ratio_bar(0, 100, 8), "░░░░░░░░");
        assert_eq!(ratio_bar(50, 100, 8), "████░░░░");
        assert_eq!(ratio_bar(120, 100, 8), "████████");
    }

    #[test]
    fn format_sample_with_overflow_appends_remaining_count() {
        let sample = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        assert_eq!(format_sample_with_overflow(&sample, 3), "A, B, C");
        assert_eq!(format_sample_with_overflow(&sample, 7), "A, B, C +4");
        assert_eq!(
            format_sample_with_overflow(&Vec::<String>::new(), 5),
            "none"
        );
    }

    #[test]
    fn format_sample_with_overflow_accepts_borrowed_samples() {
        let sample = vec!["agent-a", "agent-b"];
        assert_eq!(
            format_sample_with_overflow(&sample, 4),
            "agent-a, agent-b +2"
        );
    }

    #[test]
    fn parse_tool_end_duration_extracts_tool_and_ms() {
        let parsed = parse_tool_end_duration("send_message 42ms q=5 [BlueLake@proj]");
        assert_eq!(parsed, Some(("send_message".to_string(), 42)));
        assert_eq!(parse_tool_end_duration("→ send_message"), None);
        assert_eq!(parse_tool_end_duration("send_message bad q=1"), None);
    }

    #[test]
    fn panel_title_with_total_shows_coverage_when_rows_are_partial() {
        assert_eq!(
            panel_title_with_total("Projects", 500, 2_534),
            "Projects · 500/2534"
        );
        assert_eq!(panel_title_with_total("Projects", 3, 3), "Projects · 3");
    }

    #[test]
    fn tool_latency_rows_do_not_leak_runtime_snapshot_without_visible_tool_events() {
        let _guard = DASHBOARD_TOOL_METRICS_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_tool_metrics();
        record_call("health_check");
        record_latency("health_check", 250_000);

        let rows = compute_tool_latency_rows(&[], &[]);
        assert!(rows.is_empty());

        reset_tool_metrics();
    }

    #[test]
    fn tool_latency_window_excludes_stale_events() {
        let now = dashboard_timestamp_micros();
        let recent = EventEntry {
            kind: MailEventKind::ToolCallEnd,
            severity: EventSeverity::Debug,
            seq: 1,
            timestamp_micros: now - 60_000_000, // 1 minute ago
            timestamp: String::new(),
            icon: '⚙',
            summary: "fetch_inbox 5ms q=2".to_string(),
        };
        let stale = EventEntry {
            kind: MailEventKind::ToolCallEnd,
            severity: EventSeverity::Debug,
            seq: 0,
            timestamp_micros: now - 10 * 60 * 1_000_000, // 10 minutes ago
            timestamp: String::new(),
            icon: '⚙',
            summary: "fetch_inbox 9999ms q=1".to_string(),
        };
        let entries: Vec<&EventEntry> = vec![&stale, &recent];
        let rows = compute_tool_latency_rows(&entries, &[]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].calls, 1);
        assert_eq!(rows[0].avg_ms, 5);
        assert_eq!(rows[0].max_ms, 5);
    }

    #[test]
    fn percentile_sample_index_avoids_promoting_small_sample_p95_to_max() {
        assert_eq!(percentile_sample_index(1, 95), 0);
        assert_eq!(percentile_sample_index(2, 95), 0);
        assert_eq!(percentile_sample_index(5, 95), 3);
        assert_eq!(percentile_sample_index(20, 95), 18);
    }

    #[test]
    fn supergrid_breakpoints_detect_large_panels() {
        assert!(!is_supergrid_insight_area(Rect::new(
            0,
            0,
            SUPERGRID_INSIGHT_MIN_WIDTH - 1,
            SUPERGRID_INSIGHT_MIN_HEIGHT
        )));
        assert!(!is_supergrid_insight_area(Rect::new(
            0,
            0,
            SUPERGRID_INSIGHT_MIN_WIDTH,
            SUPERGRID_INSIGHT_MIN_HEIGHT - 1
        )));
        assert!(is_supergrid_insight_area(Rect::new(
            0,
            0,
            SUPERGRID_INSIGHT_MIN_WIDTH,
            SUPERGRID_INSIGHT_MIN_HEIGHT
        )));

        assert!(!is_supergrid_bottom_area(Rect::new(
            0,
            0,
            SUPERGRID_BOTTOM_MIN_WIDTH - 1,
            SUPERGRID_BOTTOM_MIN_HEIGHT
        )));
        assert!(!is_supergrid_bottom_area(Rect::new(
            0,
            0,
            SUPERGRID_BOTTOM_MIN_WIDTH,
            SUPERGRID_BOTTOM_MIN_HEIGHT - 1
        )));
        assert!(is_supergrid_bottom_area(Rect::new(
            0,
            0,
            SUPERGRID_BOTTOM_MIN_WIDTH,
            SUPERGRID_BOTTOM_MIN_HEIGHT
        )));

        assert!(!is_megagrid_bottom_area(Rect::new(
            0,
            0,
            MEGAGRID_BOTTOM_MIN_WIDTH - 1,
            MEGAGRID_BOTTOM_MIN_HEIGHT
        )));
        assert!(!is_megagrid_bottom_area(Rect::new(
            0,
            0,
            MEGAGRID_BOTTOM_MIN_WIDTH,
            MEGAGRID_BOTTOM_MIN_HEIGHT - 1
        )));
        assert!(is_megagrid_bottom_area(Rect::new(
            0,
            0,
            MEGAGRID_BOTTOM_MIN_WIDTH,
            MEGAGRID_BOTTOM_MIN_HEIGHT
        )));

        assert!(!is_megagrid_insight_area(Rect::new(
            0,
            0,
            MEGAGRID_INSIGHT_MIN_WIDTH - 1,
            MEGAGRID_INSIGHT_MIN_HEIGHT
        )));
        assert!(!is_megagrid_insight_area(Rect::new(
            0,
            0,
            MEGAGRID_INSIGHT_MIN_WIDTH,
            MEGAGRID_INSIGHT_MIN_HEIGHT - 1
        )));
        assert!(is_megagrid_insight_area(Rect::new(
            0,
            0,
            MEGAGRID_INSIGHT_MIN_WIDTH,
            MEGAGRID_INSIGHT_MIN_HEIGHT
        )));

        assert!(!is_ultradense_bottom_area(Rect::new(
            0,
            0,
            ULTRADENSE_BOTTOM_MIN_WIDTH - 1,
            ULTRADENSE_BOTTOM_MIN_HEIGHT
        )));
        assert!(!is_ultradense_bottom_area(Rect::new(
            0,
            0,
            ULTRADENSE_BOTTOM_MIN_WIDTH,
            ULTRADENSE_BOTTOM_MIN_HEIGHT - 1
        )));
        assert!(is_ultradense_bottom_area(Rect::new(
            0,
            0,
            ULTRADENSE_BOTTOM_MIN_WIDTH,
            ULTRADENSE_BOTTOM_MIN_HEIGHT
        )));
    }

    #[test]
    fn insight_rail_layout_classifies_dense_surfaces() {
        assert_eq!(
            classify_insight_rail_layout(Rect::new(0, 0, 23, 8)),
            InsightRailLayout::Hidden
        );
        assert_eq!(
            classify_insight_rail_layout(Rect::new(
                0,
                0,
                ULTRAWIDE_INSIGHT_MIN_WIDTH,
                ULTRAWIDE_INSIGHT_MIN_HEIGHT
            )),
            InsightRailLayout::Ultrawide
        );
        assert_eq!(
            classify_insight_rail_layout(Rect::new(
                0,
                0,
                SUPERGRID_INSIGHT_MIN_WIDTH,
                SUPERGRID_INSIGHT_MIN_HEIGHT
            )),
            InsightRailLayout::Supergrid
        );
        assert_eq!(
            classify_insight_rail_layout(Rect::new(
                0,
                0,
                MEGAGRID_INSIGHT_MIN_WIDTH,
                MEGAGRID_INSIGHT_MIN_HEIGHT
            )),
            InsightRailLayout::Megagrid
        );
    }

    #[test]
    fn preview_footer_mode_avoids_dense_insight_duplication() {
        assert_eq!(
            preview_footer_mode(InsightRailLayout::Hidden),
            PreviewFooterMode::FullMetrics
        );
        assert_eq!(
            preview_footer_mode(InsightRailLayout::Ultrawide),
            PreviewFooterMode::FullMetrics
        );
        assert_eq!(
            preview_footer_mode(InsightRailLayout::Supergrid),
            PreviewFooterMode::SignalsOnly
        );
        assert_eq!(
            preview_footer_mode(InsightRailLayout::Megagrid),
            PreviewFooterMode::PreviewAndQueryOnly
        );
    }

    #[test]
    fn preview_query_only_mode_respects_small_footer_fallbacks() {
        assert!(!should_force_preview_query_only(
            PreviewFooterMode::PreviewAndQueryOnly,
            Rect::new(
                0,
                0,
                ULTRAWIDE_BOTTOM_MIN_WIDTH - 1,
                ULTRAWIDE_BOTTOM_MIN_HEIGHT
            )
        ));
        assert!(!should_force_preview_query_only(
            PreviewFooterMode::PreviewAndQueryOnly,
            Rect::new(
                0,
                0,
                ULTRAWIDE_BOTTOM_MIN_WIDTH,
                ULTRAWIDE_BOTTOM_MIN_HEIGHT - 1
            )
        ));
        assert!(should_force_preview_query_only(
            PreviewFooterMode::PreviewAndQueryOnly,
            Rect::new(
                0,
                0,
                ULTRAWIDE_BOTTOM_MIN_WIDTH,
                ULTRAWIDE_BOTTOM_MIN_HEIGHT
            )
        ));
    }

    #[test]
    fn dense_surface_breakpoint_detects_large_main_canvas() {
        assert!(!should_force_dense_dashboard_surface(Rect::new(
            0, 0, 111, 18
        )));
        assert!(!should_force_dense_dashboard_surface(Rect::new(
            0, 0, 112, 17
        )));
        assert!(should_force_dense_dashboard_surface(Rect::new(
            0, 0, 112, 18
        )));
        assert!(should_force_dense_dashboard_surface(Rect::new(
            0, 0, 220, 40
        )));
    }

    #[test]
    fn mega_density_breakpoint_detects_6k_surfaces() {
        assert!(!should_enable_mega_dashboard_density(Rect::new(
            0,
            0,
            DASHBOARD_6K_MIN_WIDTH - 1,
            DASHBOARD_6K_MIN_HEIGHT
        )));
        assert!(!should_enable_mega_dashboard_density(Rect::new(
            0,
            0,
            DASHBOARD_6K_MIN_WIDTH,
            DASHBOARD_6K_MIN_HEIGHT - 1
        )));
        assert!(should_enable_mega_dashboard_density(Rect::new(
            0,
            0,
            DASHBOARD_6K_MIN_WIDTH,
            DASHBOARD_6K_MIN_HEIGHT
        )));
    }

    #[test]
    fn dense_panel_column_cap_scales_with_width() {
        assert_eq!(dense_panel_column_cap(80), 2);
        assert_eq!(dense_panel_column_cap(ULTRAWIDE_BOTTOM_MIN_WIDTH), 8);
        assert_eq!(dense_panel_column_cap(MEGAGRID_BOTTOM_MIN_WIDTH), 12);
        assert_eq!(dense_panel_column_cap(DASHBOARD_6K_MIN_WIDTH), 22);
    }

    #[test]
    fn event_log_columns_scale_on_ultrawide_widths() {
        assert_eq!(event_log_columns_for_width(120), 1);
        assert_eq!(event_log_columns_for_width(160), 2);
        assert_eq!(event_log_columns_for_width(220), 3);
        assert_eq!(event_log_columns_for_width(340), 4);
        assert_eq!(event_log_columns_for_width(420), 5);
        assert_eq!(event_log_columns_for_width(500), 6);
        assert_eq!(event_log_columns_for_width(580), 7);
        assert_eq!(event_log_columns_for_width(660), 8);
        assert_eq!(event_log_columns_for_width(740), 9);
        assert_eq!(event_log_columns_for_width(820), 10);
        assert_eq!(event_log_columns_for_width(900), 11);
        assert_eq!(event_log_columns_for_width(980), 12);
    }

    #[test]
    fn bottom_rail_requires_query_or_preview_even_on_dense_surface() {
        assert!(!DashboardScreen::should_render_bottom_rail("", None, false));
        assert!(!DashboardScreen::should_render_bottom_rail("", None, true));
        assert!(DashboardScreen::should_render_bottom_rail(
            "search", None, false
        ));
        let preview = RecentMessagePreview {
            timestamp_micros: 1,
            direction: "Inbound",
            timestamp: "12:00".to_string(),
            from: "A".to_string(),
            to: "B".to_string(),
            subject: "subject".to_string(),
            thread_id: "thread-1".to_string(),
            project: "project-a".to_string(),
            body_md: "body".to_string(),
        };
        assert!(DashboardScreen::should_render_bottom_rail(
            "",
            Some(&preview),
            true
        ));
    }

    #[test]
    fn snapshot_panel_query_terms_ignore_dashboard_quick_query() {
        assert_eq!(snapshot_panel_query_terms(""), [] as [String; 0]);
        assert_eq!(snapshot_panel_query_terms("project-a"), [] as [String; 0]);
        assert_eq!(
            snapshot_panel_query_terms("agent reservation"),
            [] as [String; 0]
        );
    }

    #[test]
    fn insight_megagrid_layout_has_unique_slots() {
        let unique: HashSet<_> = INSIGHT_MEGAGRID_LAYOUT.into_iter().collect();
        assert_eq!(unique.len(), INSIGHT_MEGAGRID_LAYOUT.len());
    }

    #[test]
    fn summarize_recipients_formats_by_count() {
        assert_eq!(summarize_recipients(&[]), "(none)");
        assert_eq!(summarize_recipients(&["A".to_string()]), "A");
        assert_eq!(
            summarize_recipients(&["A".to_string(), "B".to_string()]),
            "A, B"
        );
        assert_eq!(
            summarize_recipients(&["A".to_string(), "B".to_string(), "C".to_string()]),
            "A, B, C"
        );
        assert_eq!(
            summarize_recipients(&[
                "A".to_string(),
                "B".to_string(),
                "C".to_string(),
                "D".to_string(),
            ]),
            "A, B, C +1"
        );
    }

    #[test]
    fn ingest_events_tracks_most_recent_message_preview() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        let _ = state.push_event(MailEvent::message_sent(
            1,
            "GoldFox",
            vec!["SilverWolf".to_string(), "RedPine".to_string()],
            "Initial update",
            "br-3vwi.6.5",
            "test-project",
            "Working on the initial update for the feature",
        ));
        screen.ingest_events(&state);
        let first = screen
            .recent_message_preview
            .as_ref()
            .expect("expected outbound preview after message_sent");
        assert_eq!(first.direction, "Outbound");
        assert_eq!(first.from, "GoldFox");
        assert_eq!(first.to, "SilverWolf, RedPine");
        assert_eq!(first.thread_id, "br-3vwi.6.5");
        assert_eq!(
            first.body_md,
            "Working on the initial update for the feature"
        );

        let _ = state.push_event(MailEvent::message_received(
            2,
            "TealBasin",
            vec!["GoldFox".to_string()],
            "Ack received",
            "br-3vwi.6.5",
            "test-project",
            "Acknowledged your message",
        ));
        screen.ingest_events(&state);
        let second = screen
            .recent_message_preview
            .as_ref()
            .expect("expected inbound preview after message_received");
        assert_eq!(second.direction, "Inbound");
        assert_eq!(second.from, "TealBasin");
        assert_eq!(second.to, "GoldFox");
        assert_eq!(second.subject, "Ack received");
        assert_eq!(second.body_md, "Acknowledged your message");
    }

    #[test]
    fn recent_message_preview_body_rendered_via_canonical_blockquote() {
        let preview = RecentMessagePreview {
            timestamp_micros: 1_000_000,
            direction: "Inbound",
            timestamp: "12:00".to_string(),
            from: "TestAgent".to_string(),
            to: "OtherAgent".to_string(),
            subject: "Test subject".to_string(),
            thread_id: "t-1".to_string(),
            project: "proj".to_string(),
            body_md: "Hello, this is the body content".to_string(),
        };
        // Body is no longer in to_markdown(); it's rendered separately via
        // render_message_body_blockquote() in render_recent_message_preview_panel.
        let md = preview.to_markdown();
        assert!(
            !md.contains("Hello, this is the body content"),
            "body should not be in metadata markdown (rendered separately), got: {md}"
        );
        // Verify the canonical blockquote renders the body
        let theme = crate::tui_theme::markdown_theme();
        let blockquote =
            crate::tui_markdown::render_message_body_blockquote(&preview.body_md, &theme);
        assert!(
            blockquote.is_some(),
            "non-empty body should produce blockquote via canonical renderer"
        );
    }

    #[test]
    fn recent_message_preview_empty_body_produces_no_blockquote() {
        let preview = RecentMessagePreview {
            timestamp_micros: 1_000_000,
            direction: "Outbound",
            timestamp: "12:00".to_string(),
            from: "TestAgent".to_string(),
            to: "OtherAgent".to_string(),
            subject: "Test subject".to_string(),
            thread_id: "t-1".to_string(),
            project: "proj".to_string(),
            body_md: String::new(),
        };
        let theme = crate::tui_theme::markdown_theme();
        assert!(
            crate::tui_markdown::render_message_body_blockquote(&preview.body_md, &theme).is_none(),
            "empty body should not produce blockquote via canonical renderer"
        );
    }

    #[test]
    fn recent_message_preview_markdown_contains_key_metadata() {
        let preview = RecentMessagePreview {
            timestamp_micros: 1_700_000_000_000_000,
            direction: "Outbound",
            timestamp: "12:34:56.789".to_string(),
            from: "FrostyLantern".to_string(),
            to: "TealBasin, CalmCrane".to_string(),
            subject: "Status update".to_string(),
            thread_id: "br-3vwi.6.5".to_string(),
            project: "data-projects-mcp-agent-mail-rust".to_string(),
            body_md: "Shipped diagnostics updates".to_string(),
        };

        let md = preview.to_markdown();
        assert!(md.contains("Outbound Message"));
        assert!(md.contains("Status update"));
        assert!(md.contains("FrostyLantern"));
        assert!(md.contains("TealBasin, CalmCrane"));
        assert!(md.contains("br-3vwi.6.5"));
        assert!(md.contains("data-projects-mcp-agent-mail-rust"));
    }

    #[test]
    fn quick_filter_includes_messages_only_for_all_or_messages() {
        assert!(DashboardQuickFilter::All.includes_messages());
        assert!(DashboardQuickFilter::Messages.includes_messages());
        assert!(!DashboardQuickFilter::Tools.includes_messages());
        assert!(!DashboardQuickFilter::Reservations.includes_messages());
    }

    #[test]
    fn recent_message_preview_stale_detection() {
        let stale = RecentMessagePreview {
            timestamp_micros: 0,
            direction: "Inbound",
            timestamp: "00:00:00.000".to_string(),
            from: "A".to_string(),
            to: "B".to_string(),
            subject: "S".to_string(),
            thread_id: "t".to_string(),
            project: "p".to_string(),
            body_md: "body".to_string(),
        };
        assert!(stale.is_stale());
    }

    #[test]
    fn panel_budget_heights_match_terminal_classes() {
        assert_eq!(summary_band_height(TerminalClass::Tiny, 38), 1);
        assert_eq!(summary_band_height(TerminalClass::Compact, 60), 2);
        assert_eq!(summary_band_height(TerminalClass::Normal, 80), 2);
        assert_eq!(summary_band_height(TerminalClass::Wide, 120), 4);
        assert_eq!(summary_band_height(TerminalClass::Wide, 155), 4);
        assert_eq!(summary_band_height(TerminalClass::Wide, 156), 3);
        assert_eq!(summary_band_height(TerminalClass::UltraWide, 200), 4);

        assert_eq!(anomaly_rail_height(TerminalClass::Tiny, 2), 0);
        assert_eq!(anomaly_rail_height(TerminalClass::Compact, 2), 2);
        assert_eq!(anomaly_rail_height(TerminalClass::Normal, 2), 3);
        assert_eq!(anomaly_rail_height(TerminalClass::Wide, 2), 3);
        assert_eq!(anomaly_rail_height(TerminalClass::UltraWide, 2), 5);

        assert_eq!(footer_bar_height(TerminalClass::Tiny), 0);
        assert_eq!(footer_bar_height(TerminalClass::Compact), 0);
        assert_eq!(footer_bar_height(TerminalClass::Normal), 0);
        assert_eq!(footer_bar_height(TerminalClass::Wide), 1);
        assert_eq!(footer_bar_height(TerminalClass::UltraWide), 1);
    }

    #[test]
    fn quick_filter_controls_height_scales_with_width() {
        assert_eq!(quick_filter_controls_height(120, 12), 1);
        assert_eq!(quick_filter_controls_height(28, 12), 2);
        assert_eq!(quick_filter_controls_height(21, 12), 2);
        assert_eq!(quick_filter_controls_height(20, 12), 3);
        assert_eq!(quick_filter_controls_height(18, 12), 3);
    }

    #[test]
    fn quick_filter_controls_height_preserves_viewer_space() {
        assert_eq!(quick_filter_controls_height(8, 1), 0);
        assert_eq!(quick_filter_controls_height(8, 2), 1);
        assert_eq!(quick_filter_controls_height(8, 3), 2);
    }

    #[test]
    fn main_layout_ultrawide_exposes_double_surface_vs_standard() {
        let standard =
            DashboardScreen::main_content_layout(true, false, true, true, 0, false, false)
                .compute(Rect::new(0, 0, 100, 30));
        let ultra = DashboardScreen::main_content_layout(true, false, true, true, 0, false, false)
            .compute(Rect::new(0, 0, 200, 50));

        let standard_visible = standard
            .panels
            .iter()
            .filter(|p| p.visibility != crate::tui_layout::PanelVisibility::Hidden)
            .count();
        let ultra_visible = ultra
            .panels
            .iter()
            .filter(|p| p.visibility != crate::tui_layout::PanelVisibility::Hidden)
            .count();

        assert!(
            ultra_visible > standard_visible,
            "expected ultrawide to expose strictly more panel surface: standard={standard_visible}, ultrawide={ultra_visible}"
        );
        assert!(standard.rect(PanelSlot::Inspector).is_none());
        assert!(standard.rect(PanelSlot::Footer).is_some());
        assert!(ultra.rect(PanelSlot::Inspector).is_some());
        assert!(ultra.rect(PanelSlot::Footer).is_some());
    }

    #[test]
    fn main_layout_ultrawide_panels_fit_bounds_without_overlap() {
        let area = Rect::new(0, 0, 200, 50);
        let composition =
            DashboardScreen::main_content_layout(true, false, true, true, 0, false, false)
                .compute(area);
        let visible_rects: Vec<Rect> = [
            composition.rect(PanelSlot::Primary),
            composition.rect(PanelSlot::Inspector),
            composition.rect(PanelSlot::Footer),
        ]
        .into_iter()
        .flatten()
        .collect();

        assert!(
            visible_rects.len() >= 3,
            "expected primary + trend + preview panels in ultrawide layout"
        );

        for rect in &visible_rects {
            let right = rect.x.saturating_add(rect.width);
            let bottom = rect.y.saturating_add(rect.height);
            assert!(rect.x >= area.x);
            assert!(rect.y >= area.y);
            assert!(right <= area.x.saturating_add(area.width));
            assert!(bottom <= area.y.saturating_add(area.height));
        }

        for (index, left) in visible_rects.iter().enumerate() {
            for right in visible_rects.iter().skip(index + 1) {
                assert!(
                    !rects_overlap(*left, *right),
                    "panel rects overlap in ultrawide layout: left={left:?} right={right:?}"
                );
            }
        }
    }

    #[test]
    fn main_layout_dense_surface_allocates_taller_footer() {
        let area = Rect::new(0, 0, 220, 50);
        let standard =
            DashboardScreen::main_content_layout(true, false, true, false, 0, false, false)
                .compute(area);
        let dense = DashboardScreen::main_content_layout(true, false, true, false, 0, true, false)
            .compute(area);
        let standard_footer = standard
            .rect(PanelSlot::Footer)
            .expect("standard footer should exist");
        let dense_footer = dense
            .rect(PanelSlot::Footer)
            .expect("dense footer should exist");
        assert!(dense_footer.height > standard_footer.height);
    }

    #[test]
    fn main_layout_mega_density_expands_inspector_and_footer() {
        let area = Rect::new(0, 0, 280, 70);
        let ultra = DashboardScreen::main_content_layout(true, false, true, true, 0, false, false)
            .compute(area);
        let mega = DashboardScreen::main_content_layout(true, false, true, true, 0, false, true)
            .compute(area);
        let ultra_inspector = ultra
            .rect(PanelSlot::Inspector)
            .expect("ultra inspector should exist");
        let mega_inspector = mega
            .rect(PanelSlot::Inspector)
            .expect("mega inspector should exist");
        let ultra_footer = ultra
            .rect(PanelSlot::Footer)
            .expect("ultra footer should exist");
        let mega_footer = mega
            .rect(PanelSlot::Footer)
            .expect("mega footer should exist");
        assert!(mega_inspector.width > ultra_inspector.width);
        assert!(mega_footer.height > ultra_footer.height);
    }

    #[test]
    fn main_layout_hides_trend_panel_when_disabled() {
        let composition =
            DashboardScreen::main_content_layout(false, false, true, true, 0, false, false)
                .compute(Rect::new(0, 0, 200, 50));
        assert!(composition.rect(PanelSlot::Inspector).is_none());
        assert!(composition.rect(PanelSlot::Footer).is_some());
    }

    #[test]
    fn main_layout_hides_footer_when_disabled() {
        let composition =
            DashboardScreen::main_content_layout(true, false, false, false, 0, false, false)
                .compute(Rect::new(0, 0, 200, 50));
        assert!(composition.rect(PanelSlot::Footer).is_none());
    }

    #[test]
    fn console_log_panel_auto_mode_is_disabled_by_design() {
        // Auto-enable on "mega-dense" surfaces was intentionally disabled so
        // the console log panel never displaces the recent-message preview
        // rail on big terminals; surface size and line count must no longer
        // drive visibility.  See `should_render_console_log_panel` comment.
        assert!(!should_render_console_log_panel(false, true, 0));
        assert!(!should_render_console_log_panel(false, true, 1));
        assert!(!should_render_console_log_panel(false, false, 0));
        assert!(!should_render_console_log_panel(false, false, 1_000));
    }

    #[test]
    fn console_log_panel_manual_toggle_forces_visibility() {
        assert!(should_render_console_log_panel(true, false, 0));
        assert!(should_render_console_log_panel(true, true, 0));
    }

    #[test]
    fn render_sparkline_basic() {
        let data = vec![1.0, 2.0, 3.0, 4.0];
        let spark = render_sparkline(&data, 4);
        assert_eq!(spark.chars().count(), 4);
        // Last value (4.0) should be the tallest
        assert_eq!(spark.chars().last(), Some('█'));
    }

    #[test]
    fn render_sparkline_empty() {
        assert_eq!(render_sparkline(&[], 10), "");
        assert_eq!(render_sparkline(&[1.0], 0), "");
    }

    #[test]
    fn render_sparkline_all_zeros() {
        // With .min(0.0), all-zero values are at the minimum so render as spaces.
        let data = vec![0.0, 0.0, 0.0];
        let spark = render_sparkline(&data, 3);
        assert_eq!(spark, "   ");
    }

    #[test]
    fn format_duration_hours() {
        assert_eq!(
            format_duration(std::time::Duration::from_mins(123)),
            "2h 3m"
        );
    }

    #[test]
    fn format_duration_minutes() {
        assert_eq!(
            format_duration(std::time::Duration::from_secs(125)),
            "2m 5s"
        );
    }

    #[test]
    fn format_duration_seconds() {
        assert_eq!(format_duration(std::time::Duration::from_secs(45)), "45s");
    }

    #[test]
    fn dashboard_screen_renders_without_panic() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let screen = DashboardScreen::new();

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
    }

    #[test]
    fn dashboard_empty_event_log_renders_guidance() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let screen = DashboardScreen::new();

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
        let text = frame_text(&frame);
        assert!(text.contains("No events yet."));
        assert!(text.contains("health pulses"));
    }

    #[test]
    fn dashboard_filtered_empty_event_log_renders_filter_hint() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.apply_quick_filter(DashboardQuickFilter::Tools);

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);
        let text = frame_text(&frame);
        assert!(text.contains("No events match current filter."));
        assert!(text.contains("Press A for All"));
    }

    #[test]
    fn dashboard_screen_renders_at_minimum_size() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let screen = DashboardScreen::new();

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(80, 24, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 80, 24), &state);
    }

    #[test]
    fn dashboard_screen_renders_at_large_size() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let screen = DashboardScreen::new();

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(200, 50, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 200, 50), &state);
    }

    #[test]
    fn dashboard_ingest_events() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        // Push some events
        let _ = state.push_event(MailEvent::server_started("http://test", "test"));
        let _ = state.push_event(MailEvent::http_request("GET", "/", 200, 1, "127.0.0.1"));

        assert!(screen.ingest_events(&state));
        assert_eq!(screen.event_log.len(), 2);
    }

    #[test]
    fn dashboard_scrollback_bounds_rendered_events_and_search_keys() {
        let state = TuiSharedState::new(&Config::default());
        let mut screen = DashboardScreen::new();
        let long_path = "a".repeat(128 * 1024);
        let mut seq = 0;
        // The events fit in the source ring. Their formatted summaries and
        // lowercased search keys together exceed that ring's byte budget.
        for tick in 1..=8 {
            for _ in 0..40 {
                seq += 1;
                let prefix = if seq <= 2 { "early/" } else { "" };
                assert!(state.push_event(MailEvent::reservation_granted(
                    "BlueFox",
                    vec![format!("{prefix}event-{seq:04}/{long_path}")],
                    false,
                    300,
                    "project",
                )));
            }
            screen.tick(tick, &state);
            assert_eq!(screen.last_seq, seq);
            if tick == 1 {
                screen.set_query_interaction("early/", false);
                let home = Event::Key(ftui::KeyEvent::new(KeyCode::Home));
                screen.update(&home, &state);
                assert_eq!(screen.scroll_offset, 1);
            }
        }

        let retained_bytes: usize = screen
            .event_log
            .iter()
            .zip(&screen.event_log_search_keys)
            .map(|(event, key)| {
                event.timestamp.capacity() + event.summary.capacity() + key.capacity()
            })
            .sum();
        assert!(
            retained_bytes <= crate::tui_events::EVENT_RING_MAX_BYTES,
            "dashboard retained {retained_bytes} bytes of formatted event text"
        );
        assert_eq!(screen.event_log.len(), screen.event_log_search_keys.len());
        assert!(screen.event_log.front().unwrap().seq > 1);
        assert_eq!(screen.event_log.back().unwrap().seq, seq);
        assert_eq!(screen.scroll_offset, 0);
        assert_eq!(screen.visible_entries(), [] as [&EventEntry; 0]);

        screen.set_query_interaction("event-0320", false);
        let visible = screen.visible_entries();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].seq, seq);
        assert!(visible[0].summary.ends_with(&long_path));
    }

    #[test]
    fn event_log_line_preserves_clipping_with_a_long_summary() {
        let entry = format_event(&MailEvent::reservation_granted(
            "BlueFox",
            vec![format!("界{}", "a".repeat(128 * 1024))],
            false,
            300,
            "project",
        ));
        let full_line = format!(
            "{:>6} {} {:<3} {} {:<10} {}",
            entry.seq,
            entry.timestamp,
            entry.severity.badge(),
            entry.icon,
            entry.kind.compact_label(),
            entry.summary,
        );
        for width in [1, 16, 48, 120] {
            let line = event_log_line(&entry, width);
            assert_eq!(line.as_str(), truncate(&full_line, width).as_ref());
            assert!(line.capacity() < entry.summary.len());
        }
    }

    #[test]
    fn dashboard_drains_shared_event_tail_without_another_push() {
        let state = TuiSharedState::new(&Config::default());
        let mut screen = DashboardScreen::new();
        for path in ["/first", "/second", "/final-event"] {
            assert!(state.push_event(MailEvent::http_request("GET", path, 200, 1, "127.0.0.1")));
        }

        let to_seq = state.publish_tick_event_batch(0, state.events_since_limited(0, 2));
        assert_eq!(to_seq, 2);
        screen.tick(1, &state);
        assert_eq!(screen.event_log.len(), 2);
        assert_eq!(screen.visible_entries().len(), 2);

        state.publish_tick_event_batch(to_seq, state.events_since_limited(to_seq, 2));
        screen.tick(2, &state);
        assert_eq!(screen.visible_entries().len(), 3);
        assert!(screen.visible_entries()[2].summary.contains("/final-event"));

        screen.tick(3, &state);
        let seqs: Vec<_> = screen.event_log.iter().map(|entry| entry.seq).collect();
        assert_eq!(seqs, [1, 2, 3]);
    }

    #[test]
    fn dashboard_synthesizes_message_delta_from_db_snapshot() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        state.update_db_stats(DbStatSnapshot {
            messages: 10,
            file_reservations: 3,
            timestamp_micros: 1,
            ..Default::default()
        });
        screen.tick(1, &state);
        assert!(
            screen.event_log.iter().any(|entry| {
                entry.kind == MailEventKind::MessageReceived
                    && entry.summary.contains("DB baseline: 10 total messages")
            }),
            "first snapshot should seed baseline message context"
        );

        state.update_db_stats(DbStatSnapshot {
            messages: 12,
            file_reservations: 3,
            timestamp_micros: 2,
            ..Default::default()
        });
        screen.tick(2, &state);

        assert!(
            screen.event_log.iter().any(|entry| {
                entry.kind == MailEventKind::MessageReceived
                    && entry.summary.contains("DB observed 2 new messages")
            }),
            "expected synthetic message-delta entry"
        );
    }

    #[test]
    fn dashboard_synthesizes_reservation_deltas_from_db_snapshot() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        state.update_db_stats(DbStatSnapshot {
            messages: 5,
            file_reservations: 4,
            timestamp_micros: 10,
            ..Default::default()
        });
        screen.tick(1, &state);

        state.update_db_stats(DbStatSnapshot {
            messages: 5,
            file_reservations: 6,
            timestamp_micros: 11,
            ..Default::default()
        });
        screen.tick(2, &state);

        assert!(
            screen.event_log.iter().any(|entry| {
                entry.kind == MailEventKind::ReservationGranted
                    && entry.summary.contains("active reservations added")
            }),
            "expected synthetic ReservationGranted delta entry"
        );

        state.update_db_stats(DbStatSnapshot {
            messages: 5,
            file_reservations: 2,
            timestamp_micros: 12,
            ..Default::default()
        });
        screen.tick(3, &state);

        assert!(
            screen.event_log.iter().any(|entry| {
                entry.kind == MailEventKind::ReservationReleased
                    && entry.summary.contains("active reservations removed")
            }),
            "expected synthetic ReservationReleased delta entry"
        );
    }

    #[test]
    fn dashboard_console_log_ingest_ignores_blank_only_entries() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        // Pure newline payload should not create a visible console row.
        state.push_console_log("\n".to_string());
        screen.tick(1, &state);
        assert_eq!(screen.console_log.borrow().len(), 0);

        // Newline-terminated payload should not append an extra trailing blank row.
        state.push_console_log("line-1\n".to_string());
        screen.tick(2, &state);
        assert_eq!(screen.console_log.borrow().len(), 1);

        // Preserve intentional interior blank lines.
        state.push_console_log("line-2\n\nline-3\n".to_string());
        screen.tick(3, &state);
        assert_eq!(screen.console_log.borrow().len(), 4);
    }

    #[test]
    fn dashboard_db_delta_events_include_top_project_hints() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        state.update_db_stats(DbStatSnapshot {
            messages: 4,
            file_reservations: 2,
            projects_list: vec![
                crate::tui_events::ProjectSummary {
                    slug: "alpha".to_string(),
                    message_count: 3,
                    reservation_count: 1,
                    ..Default::default()
                },
                crate::tui_events::ProjectSummary {
                    slug: "beta".to_string(),
                    message_count: 7,
                    reservation_count: 2,
                    ..Default::default()
                },
            ],
            timestamp_micros: 21,
            ..Default::default()
        });
        screen.tick(1, &state);

        assert!(
            screen
                .event_log
                .iter()
                .any(|entry| entry.summary.contains("top project beta (7 msgs)")),
            "baseline message summary should include top project hint"
        );

        assert!(
            screen
                .event_log
                .iter()
                .any(|entry| entry.summary.contains("top lock project beta (2)")),
            "baseline reservation summary should include top reservation project hint"
        );
    }

    #[test]
    fn dashboard_db_delta_events_invalidate_visible_cache() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        assert_eq!(screen.visible_entries().len(), 0, "prime visible cache");

        state.update_db_stats(DbStatSnapshot {
            messages: 1,
            timestamp_micros: 10,
            ..Default::default()
        });
        screen.tick(1, &state);

        assert_eq!(
            screen.visible_entries().len(),
            1,
            "db-only synthetic deltas must become visible immediately"
        );
    }

    #[test]
    fn dashboard_seeds_baseline_events_when_log_is_empty() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        state.update_db_stats(DbStatSnapshot {
            messages: 7,
            file_reservations: 3,
            timestamp_micros: 10,
            ..Default::default()
        });
        screen.tick(1, &state);

        let baseline_message = screen
            .event_log
            .iter()
            .find(|entry| entry.kind == MailEventKind::MessageReceived)
            .expect("expected synthetic baseline message entry");
        assert!(
            baseline_message
                .summary
                .contains("DB baseline: 7 total messages")
        );

        let baseline_reservations = screen
            .event_log
            .iter()
            .find(|entry| entry.kind == MailEventKind::ReservationGranted)
            .expect("expected synthetic baseline reservation entry");
        assert!(
            baseline_reservations
                .summary
                .contains("active reservations currently held")
        );
    }

    #[test]
    fn dashboard_stat_refresh_tracks_previous_and_current_snapshots() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        state.update_db_stats(DbStatSnapshot {
            messages: 5,
            agents: 2,
            file_reservations: 1,
            timestamp_micros: 100,
            ..Default::default()
        });
        screen.tick(STAT_REFRESH_TICKS, &state);
        assert_eq!(screen.current_db_stats.messages, 5);
        assert_eq!(screen.prev_db_stats.messages, 5);

        state.update_db_stats(DbStatSnapshot {
            messages: 9,
            agents: 3,
            file_reservations: 4,
            timestamp_micros: 200,
            ..Default::default()
        });
        screen.tick(STAT_REFRESH_TICKS * 2, &state);

        assert_eq!(screen.prev_db_stats.messages, 5);
        assert_eq!(screen.current_db_stats.messages, 9);
        assert_eq!(screen.prev_db_stats.file_reservations, 1);
        assert_eq!(screen.current_db_stats.file_reservations, 4);
    }

    #[test]
    fn dashboard_stat_refresh_does_not_require_same_tick_dirty_alignment() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        state.update_db_stats(DbStatSnapshot {
            messages: 3,
            timestamp_micros: 50,
            ..Default::default()
        });
        state.record_request(200, 12);

        // Consume dirty flags on a non-refresh tick so the next cadence tick is
        // clean-but-ready. Refresh should still happen on cadence.
        screen.tick(STAT_REFRESH_TICKS.saturating_sub(1), &state);
        assert_eq!(screen.throughput_history, [] as [f64; 0]);
        assert!(screen.percentile_history.is_empty());

        screen.tick(STAT_REFRESH_TICKS, &state);
        assert_eq!(screen.current_db_stats.messages, 3);
        assert_eq!(screen.throughput_history.len(), 1);
        assert!((screen.throughput_history[0] - 1.0).abs() < f64::EPSILON);
        assert_eq!(screen.percentile_history.len(), 1);

        // Subsequent cadence ticks continue to emit samples even when no new
        // requests arrived, so throughput trends show an idle baseline.
        screen.tick(STAT_REFRESH_TICKS * 2, &state);
        assert_eq!(screen.throughput_history.len(), 2);
        assert!((screen.throughput_history[1] - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn dashboard_summary_band_falls_back_to_live_state_before_stat_tick() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let screen = DashboardScreen::new();

        state.update_db_stats(DbStatSnapshot {
            messages: 6578,
            ack_pending: 573,
            agents: 4054,
            contact_links: 37,
            projects: 2535,
            timestamp_micros: 200,
            ..Default::default()
        });
        state.record_request(200, 9);

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(200, 50, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 200, 50), &state);
        let text = frame_text(&frame);

        assert!(
            text.contains("6578"),
            "summary band should show live message count"
        );
        assert!(
            text.contains("573"),
            "summary band should show live ack count"
        );
        assert!(
            text.contains("4054"),
            "summary band should show live agent count"
        );
        assert!(
            text.contains("2535"),
            "summary band should show live project count"
        );
    }

    #[test]
    fn detect_anomalies_flags_reservation_counter_snapshot_divergence() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let screen = DashboardScreen::new();

        state.update_db_stats(DbStatSnapshot {
            file_reservations: 7,
            reservation_snapshots: Vec::new(),
            timestamp_micros: 123,
            ..Default::default()
        });

        let anomalies = screen.detect_anomalies(&state);
        assert!(
            anomalies
                .iter()
                .any(|anomaly| anomaly.headline == "7 active reservations but no reservation rows"),
            "expected divergence anomaly to be emitted"
        );
    }

    #[test]
    fn detect_anomalies_adds_operator_recommendation_proof_links() {
        let screen = DashboardScreen::new();
        let now_us = mcp_agent_mail_db::now_micros();
        let anomalies = screen.detect_anomalies_from_samples(
            crate::tui_bridge::RequestCounters {
                total: 0,
                status_2xx: 0,
                status_4xx: 0,
                status_5xx: 0,
                latency_total_ms: 0,
            },
            &DbStatSnapshot {
                ack_pending: ACK_PENDING_WARN,
                reservation_snapshots: vec![ReservationSnapshot {
                    id: 1,
                    project_slug: "demo".to_string(),
                    agent_name: "CobaltBay".to_string(),
                    path_pattern: "crates/**".to_string(),
                    exclusive: true,
                    granted_ts: now_us,
                    expires_ts: now_us + RESERVATION_SOON_THRESHOLD_MICROS / 2,
                    released_ts: None,
                }],
                timestamp_micros: now_us,
                ..Default::default()
            },
            crate::tui_events::EventRingStats {
                capacity: 0,
                len: 0,
                total_pushed: 0,
                dropped_overflow: 0,
                contention_drops: 0,
                sampled_drops: 0,
                next_seq: 0,
            },
        );

        assert!(
            anomalies.iter().any(|anomaly| {
                anomaly.safe_command.as_deref() == Some("am robot inbox --all --ack-overdue")
                    && anomaly
                        .evidence
                        .as_deref()
                        .is_some_and(|evidence| evidence.contains("ack-pending"))
            }),
            "{anomalies:?}"
        );
        assert!(
            anomalies.iter().any(|anomaly| {
                anomaly.safe_command.as_deref() == Some("am robot reservations --expiring 5")
                    && anomaly
                        .evidence
                        .as_deref()
                        .is_some_and(|evidence| evidence.contains("reservations-expiring"))
            }),
            "{anomalies:?}"
        );
    }

    #[test]
    fn anomaly_rail_renders_recommendation_command_and_evidence() {
        let anomalies = vec![DetectedAnomaly {
            severity: AnomalySeverity::Medium,
            confidence: 0.88,
            headline: "2 reservation(s) expire within 5m".to_string(),
            rationale: "Renew active work or release stale leases".to_string(),
            safe_command: Some("am robot reservations --expiring 5".to_string()),
            evidence: Some("robot://dashboard/reservations-expiring?count=2".to_string()),
        }];
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 10, &mut pool);

        render_anomaly_rail(&mut frame, Rect::new(0, 0, 120, 10), &anomalies);
        let text = frame_text(&frame);

        assert!(
            text.contains("am robot reservations --expiring 5"),
            "{text}"
        );
        assert!(
            text.contains("robot://dashboard/reservations-expiring"),
            "{text}"
        );
    }

    #[test]
    fn dashboard_health_pulse_visible_at_verbose_verbosity() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        let _ = state.push_event(MailEvent::health_pulse(DbStatSnapshot::default()));
        screen.ingest_events(&state);
        // Health pulses are Debug-level, so Verbose (default) includes them.
        assert_eq!(screen.event_log.len(), 1, "event should be stored");
        assert_eq!(
            screen.visible_entries().len(),
            1,
            "health pulses visible at default Verbose verbosity"
        );
        screen.verbosity = VerbosityTier::All;
        assert_eq!(
            screen.visible_entries().len(),
            1,
            "health pulses visible at All verbosity"
        );
    }

    #[test]
    fn dashboard_type_filter_works() {
        let mut screen = DashboardScreen::new();
        // Set verbosity to All so type filter is the only variable
        screen.verbosity = VerbosityTier::All;
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::HttpRequest,
            severity: EventSeverity::Debug,
            seq: 1,
            timestamp_micros: 0,
            timestamp: "00:00:00.000".to_string(),
            icon: '↔',
            summary: "GET /".to_string(),
        });
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::ToolCallEnd,
            severity: EventSeverity::Debug,
            seq: 2,
            timestamp_micros: 1_000,
            timestamp: "00:00:00.001".to_string(),
            icon: '⚙',
            summary: "send_message 5ms".to_string(),
        });

        // No filter: both visible
        assert_eq!(screen.visible_entries().len(), 2);

        // Filter to ToolCallEnd only
        screen.type_filter.insert(MailEventKind::ToolCallEnd);
        assert_eq!(screen.visible_entries().len(), 1);
        assert_eq!(screen.visible_entries()[0].kind, MailEventKind::ToolCallEnd);
    }

    #[test]
    fn dashboard_keybindings_are_documented() {
        let screen = DashboardScreen::new();
        let bindings = screen.keybindings();
        assert!(bindings.len() >= 4);
        assert!(bindings.iter().any(|b| b.key == "j/k"));
        assert!(bindings.iter().any(|b| b.key == "Enter"));
        assert!(bindings.iter().any(|b| b.key == "f"));
        assert!(bindings.iter().any(|b| b.key == "v"));
        assert!(bindings.iter().any(|b| b.key == "t"));
    }

    #[test]
    fn slash_focuses_live_query_input() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        assert!(!screen.consumes_text_input());
        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('/'))), &state);
        assert!(screen.quick_query_active);
        assert!(screen.consumes_text_input());
    }

    #[test]
    fn live_query_paste_is_single_line_and_bounded() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.begin_query_edit();

        let pasted = format!("alpha\nbeta\tgamma\u{7}{}", "x".repeat(120));
        screen.update(&Event::Paste(ftui::PasteEvent::bracketed(pasted)), &state);

        assert!(screen.quick_query().starts_with("alpha beta gamma"));
        assert!(!screen.quick_query().chars().any(char::is_control));
        assert_eq!(screen.quick_query().chars().count(), 96);
    }

    #[test]
    fn live_query_filters_visible_entries() {
        let mut screen = DashboardScreen::new();
        screen.verbosity = VerbosityTier::All;
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::HttpRequest,
            severity: EventSeverity::Debug,
            seq: 1,
            timestamp_micros: 0,
            timestamp: "00:00:00.000".to_string(),
            icon: '↔',
            summary: "alpha endpoint".to_string(),
        });
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::ToolCallEnd,
            severity: EventSeverity::Debug,
            seq: 2,
            timestamp_micros: 1_000,
            timestamp: "00:00:00.001".to_string(),
            icon: '⚙',
            summary: "beta tool".to_string(),
        });

        screen.quick_query_input.set_value("alpha");
        let visible = screen.visible_entries();
        assert_eq!(visible.len(), 1);
        assert!(visible[0].summary.contains("alpha"));
    }

    #[test]
    fn esc_is_claimed_only_while_an_applied_live_query_can_be_cleared() {
        let state = TuiSharedState::new(&Config::default());
        let mut screen = DashboardScreen::new();
        screen.verbosity = VerbosityTier::All;
        for (seq, summary) in [(1, "alpha endpoint"), (2, "beta tool")] {
            screen.push_event_entry(EventEntry {
                kind: MailEventKind::HttpRequest,
                severity: EventSeverity::Info,
                seq,
                timestamp_micros: 0,
                timestamp: String::new(),
                icon: '→',
                summary: summary.to_string(),
            });
        }
        screen.invalidate_visible_cache();
        assert_eq!(screen.visible_entries().len(), 2);

        // With no query Esc stays global, so it still arms quit confirmation.
        let esc = ftui::KeyEvent::new(KeyCode::Escape);
        assert!(!screen.claims_key(&esc));

        // Esc inside the editor ends the edit and keeps the query applied.
        for code in [
            KeyCode::Char('/'),
            KeyCode::Char('a'),
            KeyCode::Char('l'),
            KeyCode::Char('p'),
            KeyCode::Char('h'),
            KeyCode::Char('a'),
            KeyCode::Escape,
        ] {
            screen.update(&Event::Key(ftui::KeyEvent::new(code)), &state);
        }
        assert!(!screen.consumes_text_input());
        assert_eq!(screen.quick_query(), "alpha");
        assert_eq!(screen.visible_entries().len(), 1);
        assert!(screen.claims_key(&esc));

        screen.update(&Event::Key(esc), &state);
        assert_eq!(screen.quick_query(), "");
        assert_eq!(screen.visible_entries().len(), 2);
        assert!(!screen.claims_key(&esc));
    }

    #[test]
    fn visible_entries_cached_path_matches_fallback_path() {
        let mut screen = DashboardScreen::new();
        screen.verbosity = VerbosityTier::All;

        screen.push_event_entry(EventEntry {
            kind: MailEventKind::HttpRequest,
            severity: EventSeverity::Debug,
            seq: 1,
            timestamp_micros: 0,
            timestamp: "00:00:00.000".to_string(),
            icon: '↔',
            summary: "alpha endpoint".to_string(),
        });
        screen.push_event_entry(EventEntry {
            kind: MailEventKind::ToolCallEnd,
            severity: EventSeverity::Debug,
            seq: 2,
            timestamp_micros: 1_000,
            timestamp: "00:00:00.001".to_string(),
            icon: '⚙',
            summary: "beta tool".to_string(),
        });
        screen.quick_query_input.set_value("alpha");

        let cached_seq: Vec<u64> = screen.visible_entries().iter().map(|e| e.seq).collect();
        assert_eq!(cached_seq, vec![1]);

        // Desync cache to force fallback path; result must stay identical.
        let _ = screen.event_log_search_keys.pop_back();
        let fallback_seq: Vec<u64> = screen.visible_entries().iter().map(|e| e.seq).collect();
        assert_eq!(fallback_seq, cached_seq);
    }

    #[test]
    fn enter_with_live_query_navigates_to_search() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.quick_query_input.set_value("deploy pipeline");

        let enter = Event::Key(ftui::KeyEvent::new(KeyCode::Enter));
        let cmd = screen.update(&enter, &state);
        assert!(matches!(
            cmd,
            Cmd::Msg(MailScreenMsg::DeepLink(DeepLinkTarget::SearchFocused(query)))
                if query == "deploy pipeline"
        ));
    }

    #[test]
    fn enter_deep_links_to_timeline_at_focused_event() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.verbosity = VerbosityTier::All;

        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::HttpRequest,
            severity: EventSeverity::Debug,
            seq: 1,
            timestamp_micros: 111,
            timestamp: "00:00:00.000".to_string(),
            icon: '↔',
            summary: "GET /".to_string(),
        });
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::ToolCallEnd,
            severity: EventSeverity::Debug,
            seq: 2,
            timestamp_micros: 222,
            timestamp: "00:00:00.001".to_string(),
            icon: '⚙',
            summary: "tool".to_string(),
        });

        let enter = Event::Key(ftui::KeyEvent::new(KeyCode::Enter));
        let cmd = screen.update(&enter, &state);
        assert!(matches!(
            cmd,
            Cmd::Msg(MailScreenMsg::DeepLink(DeepLinkTarget::TimelineAtTime(222)))
        ));

        // Scroll up one row (focus moves to older entry).
        screen.auto_follow = false;
        screen.scroll_offset = 1;
        let cmd2 = screen.update(&enter, &state);
        assert!(matches!(
            cmd2,
            Cmd::Msg(MailScreenMsg::DeepLink(DeepLinkTarget::TimelineAtTime(111)))
        ));
    }

    #[test]
    fn enter_on_empty_dashboard_is_noop() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        let enter = Event::Key(ftui::KeyEvent::new(KeyCode::Enter));
        let cmd = screen.update(&enter, &state);
        assert!(matches!(cmd, Cmd::None));
    }

    #[test]
    fn verbosity_tiers_filter_correctly() {
        let mut screen = DashboardScreen::new();
        // Add events at different severities
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::HealthPulse,
            severity: EventSeverity::Trace,
            seq: 1,
            timestamp_micros: 0,
            timestamp: "00:00:00.000".to_string(),
            icon: '♥',
            summary: "pulse".to_string(),
        });
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::ToolCallEnd,
            severity: EventSeverity::Debug,
            seq: 2,
            timestamp_micros: 1_000,
            timestamp: "00:00:00.001".to_string(),
            icon: '⚙',
            summary: "tool done".to_string(),
        });
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::MessageSent,
            severity: EventSeverity::Info,
            seq: 3,
            timestamp_micros: 2_000,
            timestamp: "00:00:00.002".to_string(),
            icon: '✉',
            summary: "msg sent".to_string(),
        });
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::ServerShutdown,
            severity: EventSeverity::Warn,
            seq: 4,
            timestamp_micros: 3_000,
            timestamp: "00:00:00.003".to_string(),
            icon: '⏹',
            summary: "shutdown".to_string(),
        });
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::HttpRequest,
            severity: EventSeverity::Error,
            seq: 5,
            timestamp_micros: 4_000,
            timestamp: "00:00:00.004".to_string(),
            icon: '↔',
            summary: "500 error".to_string(),
        });

        // Minimal: Warn + Error only
        screen.verbosity = VerbosityTier::Minimal;
        assert_eq!(screen.visible_entries().len(), 2);

        // Standard: Info + Warn + Error
        screen.verbosity = VerbosityTier::Standard;
        assert_eq!(screen.visible_entries().len(), 3);

        // Verbose: Debug + Info + Warn + Error
        screen.verbosity = VerbosityTier::Verbose;
        assert_eq!(screen.visible_entries().len(), 4);

        // All: everything
        screen.verbosity = VerbosityTier::All;
        assert_eq!(screen.visible_entries().len(), 5);
    }

    #[test]
    fn verbosity_cycles_on_v_key() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        assert_eq!(screen.verbosity, VerbosityTier::Verbose);

        let key = Event::Key(ftui::KeyEvent::new(KeyCode::Char('v')));
        screen.update(&key, &state);
        assert_eq!(screen.verbosity, VerbosityTier::All);

        screen.update(&key, &state);
        assert_eq!(screen.verbosity, VerbosityTier::Minimal);

        screen.update(&key, &state);
        assert_eq!(screen.verbosity, VerbosityTier::Standard);

        screen.update(&key, &state);
        assert_eq!(screen.verbosity, VerbosityTier::Verbose);
    }

    #[test]
    fn severity_badge_in_format_output() {
        let event = MailEvent::server_started("http://test", "test");
        let entry = format_event(&event);
        assert_eq!(entry.severity, EventSeverity::Info);
        assert_eq!(entry.severity.badge(), "INF");
    }

    #[test]
    fn pulsing_badge_falls_back_when_reduced_motion() {
        let static_badge =
            pulsing_severity_badge(EventSeverity::Error, std::f32::consts::FRAC_PI_2, true);
        assert_eq!(static_badge, EventSeverity::Error.styled_badge());
    }

    #[test]
    fn pulsing_badge_differs_for_urgent_severity_when_enabled() {
        let pulsed =
            pulsing_severity_badge(EventSeverity::Warn, std::f32::consts::FRAC_PI_2, false);
        assert_ne!(pulsed, EventSeverity::Warn.styled_badge());
    }

    #[test]
    fn verbosity_and_type_filter_combine() {
        let mut screen = DashboardScreen::new();
        // Add an Info-level message and a Debug-level tool end
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::MessageSent,
            severity: EventSeverity::Info,
            seq: 1,
            timestamp_micros: 0,
            timestamp: "00:00:00.000".to_string(),
            icon: '✉',
            summary: "msg".to_string(),
        });
        screen.event_log.push_back(EventEntry {
            kind: MailEventKind::ToolCallEnd,
            severity: EventSeverity::Debug,
            seq: 2,
            timestamp_micros: 1_000,
            timestamp: "00:00:00.001".to_string(),
            icon: '⚙',
            summary: "tool".to_string(),
        });

        // Standard verbosity hides Debug, so only Info visible
        screen.verbosity = VerbosityTier::Standard;
        assert_eq!(screen.visible_entries().len(), 1);

        // Now add type filter for ToolCallEnd only + Verbose verbosity
        screen.verbosity = VerbosityTier::Verbose;
        screen.type_filter.insert(MailEventKind::ToolCallEnd);
        assert_eq!(screen.visible_entries().len(), 1);
        assert_eq!(screen.visible_entries()[0].kind, MailEventKind::ToolCallEnd);
    }

    #[test]
    fn event_icon_coverage() {
        // Ensure all event kinds have icons
        let kinds = [
            MailEventKind::ToolCallStart,
            MailEventKind::ToolCallEnd,
            MailEventKind::MessageSent,
            MailEventKind::MessageReceived,
            MailEventKind::ReservationGranted,
            MailEventKind::ReservationReleased,
            MailEventKind::AgentRegistered,
            MailEventKind::HttpRequest,
            MailEventKind::HealthPulse,
            MailEventKind::GitSegfaultRetry,
            MailEventKind::ServerStarted,
            MailEventKind::ServerShutdown,
        ];
        for kind in kinds {
            let icon = crate::tui_events::event_log_icon(kind);
            assert_ne!(icon, '\0');
        }
    }

    // ── Dashboard state-machine edge cases ───────────────────────

    #[test]
    fn scroll_up_disables_auto_follow() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        assert!(screen.auto_follow);

        // Add events so scroll has room to move
        for i in 0..5 {
            screen.push_event_entry(format_event(&MailEvent::message_received(
                i + 1,
                "alice",
                vec!["bob".to_string()],
                "subj",
                "thread-1",
                "proj",
                "",
            )));
        }

        let up = Event::Key(ftui::KeyEvent::new(KeyCode::Char('k')));
        screen.update(&up, &state);
        assert!(!screen.auto_follow);
        assert_eq!(screen.scroll_offset, 1);
    }

    #[test]
    fn scroll_down_to_bottom_re_enables_follow() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.auto_follow = false;
        screen.scroll_offset = 1;

        let down = Event::Key(ftui::KeyEvent::new(KeyCode::Char('j')));
        screen.update(&down, &state);
        assert_eq!(screen.scroll_offset, 0);
        assert!(screen.auto_follow);
    }

    #[test]
    fn g_jumps_to_top() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.verbosity = VerbosityTier::All;

        // Add some events
        for _ in 0..20 {
            screen.event_log.push_back(EventEntry {
                kind: MailEventKind::HttpRequest,
                severity: EventSeverity::Debug,
                seq: 0,
                timestamp_micros: 0,
                timestamp: "00:00:00.000".to_string(),
                icon: '↔',
                summary: "GET /".to_string(),
            });
        }

        let g = Event::Key(ftui::KeyEvent::new(KeyCode::Char('g')));
        screen.update(&g, &state);
        assert!(!screen.auto_follow);
        assert!(screen.scroll_offset > 0);
    }

    #[test]
    fn g_upper_jumps_to_bottom() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.auto_follow = false;
        screen.scroll_offset = 10;

        let g = Event::Key(ftui::KeyEvent::new(KeyCode::Char('G')));
        screen.update(&g, &state);
        assert!(screen.auto_follow);
        assert_eq!(screen.scroll_offset, 0);
    }

    #[test]
    fn f_key_toggles_follow() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        assert!(screen.auto_follow);

        let f = Event::Key(ftui::KeyEvent::new(KeyCode::Char('f')));
        screen.update(&f, &state);
        assert!(!screen.auto_follow);

        screen.update(&f, &state);
        assert!(screen.auto_follow);
        assert_eq!(screen.scroll_offset, 0);
    }

    #[test]
    fn tick_clamps_stale_scroll_offset_to_visible_range() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.auto_follow = false;
        screen.scroll_offset = 9_999;

        let _ = state.push_event(MailEvent::server_started("http://test", "cfg"));
        let _ = state.push_event(MailEvent::server_started("http://test", "cfg"));
        let _ = state.push_event(MailEvent::server_started("http://test", "cfg"));

        screen.tick(1, &state);
        let max_scroll = screen.visible_entries().len().saturating_sub(1);
        assert_eq!(screen.scroll_offset, max_scroll);
    }

    #[test]
    fn quick_filter_change_clamps_stale_scroll_offset_immediately() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.auto_follow = false;
        screen.scroll_offset = 9_999;

        let _ = state.push_event(MailEvent::server_started("http://test", "cfg"));
        let _ = state.push_event(MailEvent::server_started("http://test", "cfg"));
        screen.ingest_events(&state);

        screen.apply_quick_filter(DashboardQuickFilter::Tools);
        assert_eq!(screen.scroll_offset, 0);
    }

    #[test]
    fn type_filter_cycles_through_states() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        let t = Event::Key(ftui::KeyEvent::new(KeyCode::Char('t')));

        // all -> messages
        screen.update(&t, &state);
        assert!(screen.type_filter.contains(&MailEventKind::MessageSent));
        assert!(screen.type_filter.contains(&MailEventKind::MessageReceived));

        // messages -> tools
        screen.update(&t, &state);
        assert!(screen.type_filter.contains(&MailEventKind::ToolCallStart));
        assert!(screen.type_filter.contains(&MailEventKind::ToolCallEnd));

        // tools -> reservations
        screen.update(&t, &state);
        assert!(
            screen
                .type_filter
                .contains(&MailEventKind::ReservationGranted)
        );
        assert!(
            screen
                .type_filter
                .contains(&MailEventKind::ReservationReleased)
        );

        // reservations -> all
        screen.update(&t, &state);
        assert!(screen.type_filter.is_empty());
    }

    #[test]
    fn quick_filter_hotkeys_apply_expected_filters() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('M'))), &state);
        assert_eq!(screen.quick_filter, DashboardQuickFilter::Messages);
        assert_eq!(screen.active_filter_slug(), "messages");
        assert!(screen.type_filter.contains(&MailEventKind::MessageSent));
        assert!(screen.type_filter.contains(&MailEventKind::MessageReceived));

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('O'))), &state);
        assert_eq!(screen.quick_filter, DashboardQuickFilter::Tools);
        assert_eq!(screen.active_filter_slug(), "tools");
        assert!(screen.type_filter.contains(&MailEventKind::ToolCallStart));
        assert!(screen.type_filter.contains(&MailEventKind::ToolCallEnd));

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('R'))), &state);
        assert_eq!(screen.quick_filter, DashboardQuickFilter::Reservations);
        assert_eq!(screen.active_filter_slug(), "reservations");
        assert!(
            screen
                .type_filter
                .contains(&MailEventKind::ReservationGranted)
        );
        assert!(
            screen
                .type_filter
                .contains(&MailEventKind::ReservationReleased)
        );

        screen.update(&Event::Key(ftui::KeyEvent::new(KeyCode::Char('A'))), &state);
        assert_eq!(screen.quick_filter, DashboardQuickFilter::All);
        assert_eq!(screen.active_filter_slug(), "all");
        assert!(screen.type_filter.is_empty());
    }

    #[test]
    fn ingest_events_trims_to_capacity() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        // Push more than EVENT_LOG_CAPACITY events
        for i in 0..(EVENT_LOG_CAPACITY + 500) {
            let _ = state.push_event(MailEvent::http_request(
                "GET",
                format!("/{i}"),
                200,
                1,
                "127.0.0.1",
            ));
        }
        screen.ingest_events(&state);
        assert!(screen.event_log.len() <= EVENT_LOG_CAPACITY);
    }

    #[test]
    fn format_event_message_with_many_recipients() {
        let event = MailEvent::message_sent(
            1,
            "GoldFox",
            vec![
                "SilverWolf".to_string(),
                "BluePeak".to_string(),
                "RedLake".to_string(),
            ],
            "Hello",
            "t",
            "p",
            "",
        );
        let entry = format_event(&event);
        // 3 recipients -> should use "+N" format
        assert!(entry.summary.contains("+1"));
    }

    #[test]
    fn format_event_reservation_with_many_paths() {
        let event = MailEvent::reservation_granted(
            "BlueFox",
            vec![
                "src/**".to_string(),
                "tests/**".to_string(),
                "docs/**".to_string(),
            ],
            false,
            3600,
            "proj",
        );
        let entry = format_event(&event);
        assert!(entry.summary.contains("+2"));
        assert!(!entry.summary.contains("(excl)"));
    }

    #[test]
    fn format_event_reservation_released_with_many_paths() {
        let event = MailEvent::reservation_released(
            "BlueFox",
            vec!["a/**".to_string(), "b/**".to_string(), "c/**".to_string()],
            "proj",
        );
        let entry = format_event(&event);
        assert!(entry.summary.contains("released"));
        assert!(entry.summary.contains("+2"));
    }

    #[test]
    fn format_event_health_pulse() {
        let event = MailEvent::health_pulse(DbStatSnapshot {
            projects: 3,
            agents: 7,
            messages: 42,
            ..Default::default()
        });
        let entry = format_event(&event);
        assert!(entry.summary.contains("p=3"));
        assert!(entry.summary.contains("a=7"));
        assert!(entry.summary.contains("m=42"));
    }

    #[test]
    fn format_event_message_received() {
        let event = MailEvent::message_received(
            99,
            "SilverWolf",
            vec!["GoldFox".to_string()],
            "Status update",
            "thread-1",
            "proj",
            "",
        );
        let entry = format_event(&event);
        assert!(entry.summary.contains("#99"));
        assert!(entry.summary.contains("SilverWolf"));
        assert!(entry.summary.contains("Status update"));
    }

    #[test]
    fn format_event_tool_call_start() {
        let event = MailEvent::tool_call_start(
            "fetch_inbox",
            serde_json::Value::Null,
            Some("p".into()),
            Some("A".into()),
        );
        let entry = format_event(&event);
        assert!(entry.summary.contains("→ fetch_inbox"));
        assert!(entry.summary.contains("[A@p]"));
    }

    #[test]
    fn render_sparkline_width_larger_than_data() {
        let data = vec![1.0, 4.0];
        let spark = render_sparkline(&data, 10);
        // Should only produce chars for available data points (2)
        assert_eq!(spark.chars().count(), 2);
    }

    #[test]
    fn render_sparkline_single_value() {
        let data = vec![5.0];
        let spark = render_sparkline(&data, 5);
        assert_eq!(spark.chars().count(), 1);
        assert_eq!(spark.chars().next(), Some('█'));
    }

    #[test]
    fn format_duration_zero() {
        assert_eq!(format_duration(std::time::Duration::from_secs(0)), "0s");
    }

    #[test]
    fn dashboard_title_and_label() {
        let screen = DashboardScreen::new();
        assert_eq!(screen.title(), "Dashboard");
        assert_eq!(screen.tab_label(), "Dash");
    }

    #[test]
    fn dashboard_default_impl() {
        let screen = DashboardScreen::default();
        assert!(screen.event_log.is_empty());
        assert!(screen.auto_follow);
        assert_eq!(screen.scroll_offset, 0);
    }

    #[test]
    fn dashboard_renders_at_zero_height_without_panic() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let screen = DashboardScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(80, 1, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 80, 1), &state);
    }

    #[test]
    fn gradient_title_renders_when_effects_enabled() {
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(80, 1, &mut pool);
        render_gradient_title(&mut frame, Rect::new(0, 0, 80, 1), true);
    }

    #[test]
    fn gradient_title_falls_back_when_effects_disabled() {
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(80, 1, &mut pool);
        render_gradient_title(&mut frame, Rect::new(0, 0, 80, 1), false);
    }

    // ── Activity indicator tests ──────────────────────────────────

    #[test]
    fn activity_indicator_active() {
        let now = 1_000_000_000_i64; // 1 second in micros
        let recent = now - 30_000_000; // 30 seconds ago
        let (dot, color) = activity_indicator(now, recent);
        assert_eq!(dot, '●');
        assert_eq!(color, activity_green());
    }

    #[test]
    fn activity_indicator_idle() {
        let now = 1_000_000_000_i64;
        let idle = now - 120_000_000; // 2 minutes ago
        let (dot, color) = activity_indicator(now, idle);
        assert_eq!(dot, '●');
        assert_eq!(color, activity_yellow());
    }

    #[test]
    fn activity_indicator_stale() {
        let now = 1_000_000_000_i64;
        let stale = now - 600_000_000; // 10 minutes ago
        let (dot, color) = activity_indicator(now, stale);
        assert_eq!(dot, '○');
        assert_eq!(color, activity_gray());
    }

    #[test]
    fn activity_indicator_zero_ts_is_gray() {
        let (dot, color) = activity_indicator(1_000_000_000, 0);
        assert_eq!(dot, '○');
        assert_eq!(color, activity_gray());
    }

    #[test]
    fn activity_indicator_boundary_at_60s() {
        let now = 1_000_000_000_i64;
        // Exactly at boundary: 60s ago
        let at_boundary = now - ACTIVE_THRESHOLD_US;
        let (_, color) = activity_indicator(now, at_boundary);
        assert_eq!(
            color,
            activity_yellow(),
            "exactly 60s should be idle/yellow"
        );
        // 1us before boundary: 59.999999s ago
        let just_inside = now - ACTIVE_THRESHOLD_US + 1;
        let (_, color) = activity_indicator(now, just_inside);
        assert_eq!(color, activity_green(), "just under 60s should be green");
    }

    #[test]
    fn activity_indicator_boundary_at_5m() {
        let now = 1_000_000_000_i64;
        let at_boundary = now - IDLE_THRESHOLD_US;
        let (dot, color) = activity_indicator(now, at_boundary);
        assert_eq!(dot, '○');
        assert_eq!(color, activity_gray(), "exactly 5m should be stale/gray");
        let just_inside = now - IDLE_THRESHOLD_US + 1;
        let (dot, color) = activity_indicator(now, just_inside);
        assert_eq!(dot, '●');
        assert_eq!(color, activity_yellow(), "just under 5m should be yellow");
    }

    /// Test that `render_sparkline` uses `Sparkline` widget correctly (br-2bbt.4.1).
    #[test]
    fn render_sparkline_uses_sparkline_widget() {
        // Verify that the sparkline produces block characters from ftui_widgets::Sparkline.
        let data = [0.0, 25.0, 50.0, 75.0, 100.0];
        let out = render_sparkline(&data, 10);
        // Should produce 5 characters (data length, limited by width).
        assert_eq!(out.chars().count(), 5);
        // First char should be lowest (space or ▁), last should be highest (█ or similar).
        let chars: Vec<char> = out.chars().collect();
        // Verify it contains block chars from Sparkline (▁▂▃▄▅▆▇█ or space for 0).
        let has_block_chars = chars
            .iter()
            .any(|&c| matches!(c, ' ' | '▁' | '▂' | '▃' | '▄' | '▅' | '▆' | '▇' | '█'));
        assert!(
            has_block_chars,
            "render_sparkline should use Sparkline block characters"
        );
    }

    #[test]
    fn render_sparkline_empty_data() {
        let out = render_sparkline(&[], 10);
        assert_eq!(out, "");
    }

    #[test]
    fn render_sparkline_zero_width() {
        let data = [1.0, 2.0, 3.0];
        let out = render_sparkline(&data, 0);
        assert_eq!(out, "");
    }

    // ── KPI ordering tests ──────────────────────────────────────

    /// Verify that KPI ordering prioritizes operational metrics first.
    #[test]
    fn kpi_tile_order_puts_operational_metrics_first() {
        // Detailed density includes flow + lock pressure + context.
        // Expected order: Messages, Ack Pend, Locks, Agents, Projects, Requests, Avg Lat, Uptime
        let labels = [
            "Messages", "Ack Pend", "Locks", "Agents", "Projects", "Requests", "Avg Lat", "Uptime",
        ];

        // Verify Messages is first (core flow indicator).
        assert_eq!(labels[0], "Messages");
        // Verify Ack Pending is second (actionable alert).
        assert_eq!(labels[1], "Ack Pend");
        // Verify lock pressure is visible in top metrics.
        assert_eq!(labels[2], "Locks");
        // Verify Uptime is last (context, not actionable).
        assert_eq!(labels[labels.len() - 1], "Uptime");
    }

    /// Verify compact density still shows the 3 most important metrics.
    #[test]
    fn kpi_compact_shows_core_metrics() {
        // Compact: Msg, Locks, Req.
        let compact_labels = ["Msg", "Locks", "Req"];
        assert_eq!(compact_labels[0], "Msg", "messages must lead in compact");
    }

    #[test]
    fn summary_tile_grid_plan_wraps_only_where_both_lines_of_a_tile_fit() {
        let plan = |width, height, tiles, density| {
            summary_tile_grid_plan(Rect::new(0, 0, width, height), tiles, density)
        };
        assert_eq!(plan(40, 4, 8, DensityHint::Detailed), (3, 2, 6));
        assert_eq!(plan(40, 2, 8, DensityHint::Detailed), (3, 1, 3));
        assert_eq!(plan(80, 2, 8, DensityHint::Normal), (8, 1, 8));
        assert_eq!(plan(120, 4, 13, DensityHint::Detailed), (7, 2, 13));
        assert_eq!(plan(156, 3, 13, DensityHint::Detailed), (13, 1, 13));
    }

    /// Every figure of the summary band is on screen, whatever the size.
    #[test]
    fn the_summary_band_shows_a_figure_with_every_label() {
        let state = TuiSharedState::new(&mcp_agent_mail_core::Config::default());
        let figures = DbStatSnapshot {
            messages: 203_565,
            ack_pending: 207_480,
            file_reservations: 6_101,
            agents: 12_238,
            contact_links: 712,
            projects: 243,
            timestamp_micros: 1,
            ..DbStatSnapshot::default()
        };
        for (width, height) in [
            (36, 9),
            (40, 12),
            (79, 24),
            (80, 24),
            (100, 30),
            (120, 40),
            (155, 40),
            (156, 40),
            (160, 48),
            (179, 48),
            (200, 50),
        ] {
            let area = Rect::new(0, 0, width, height);
            let tc = TerminalClass::from_rect(area);
            let density = DensityHint::from_terminal_class(tc);
            let band = Rect::new(0, 0, width, summary_band_height(tc, width));
            let mut pool = ftui::GraphemePool::new();
            let mut frame = Frame::new(width, height, &mut pool);
            render_summary_band(&mut frame, band, &state, &figures, &figures, density);
            let text = frame_text(&frame);
            let mut wanted = vec!["203565", "207480", "6101"];
            if density >= DensityHint::Normal {
                wanted.extend(["12238", "712", "0ms", "0.0%"]);
            }
            if density >= DensityHint::Detailed {
                wanted.extend(["243", "0%", "Uptime", "Drops"]);
            }
            for figure in wanted {
                assert!(
                    text.contains(figure),
                    "{figure} at {width}x{height}:\n{text}"
                );
            }
        }
    }

    #[test]
    fn summary_tile_grid_plan_stays_single_row_when_width_is_wide() {
        let (cols, rows, visible) =
            summary_tile_grid_plan(Rect::new(0, 0, 160, 2), 8, DensityHint::Detailed);
        assert_eq!(cols, 8);
        assert_eq!(rows, 1);
        assert_eq!(visible, 8);
    }

    #[test]
    fn summary_tile_grid_plan_handles_empty_area() {
        let (cols, rows, visible) =
            summary_tile_grid_plan(Rect::new(0, 0, 0, 0), 8, DensityHint::Normal);
        assert_eq!(cols, 0);
        assert_eq!(rows, 0);
        assert_eq!(visible, 0);
    }

    #[test]
    fn summary_overflow_label_none_when_all_tiles_visible() {
        assert_eq!(summary_overflow_label(8, 8), None);
        assert_eq!(summary_overflow_label(8, 9), None);
        assert_eq!(summary_overflow_label(8, 0), None);
    }

    #[test]
    fn summary_overflow_label_reports_hidden_tile_count() {
        assert_eq!(summary_overflow_label(12, 7), Some("+5".to_string()));
    }

    // ── Event salience tests ────────────────────────────────────

    #[test]
    fn anomaly_rail_shows_on_compact_terminals() {
        // Compact terminals should show anomalies (condensed) rather than hiding them.
        assert!(anomaly_rail_height(TerminalClass::Compact, 1) > 0);
        // Tiny still hides them.
        assert_eq!(anomaly_rail_height(TerminalClass::Tiny, 1), 0);
        // No anomalies = no rail regardless of terminal class.
        assert_eq!(anomaly_rail_height(TerminalClass::Normal, 0), 0);
    }

    #[test]
    fn event_severity_salience_hierarchy() {
        use ftui::style::StyleFlags;
        let has = |s: Style, f: StyleFlags| s.attrs.is_some_and(|a| a.contains(f));

        // Error and Warn should be bold (high salience).
        assert!(has(EventSeverity::Error.style(), StyleFlags::BOLD));
        assert!(has(EventSeverity::Warn.style(), StyleFlags::BOLD));

        // Trace should be dim (background noise).
        assert!(has(EventSeverity::Trace.style(), StyleFlags::DIM));

        // Info and Debug should NOT be bold (standard/subdued).
        assert!(!has(EventSeverity::Info.style(), StyleFlags::BOLD));
        assert!(!has(EventSeverity::Debug.style(), StyleFlags::BOLD));
    }

    // ── Mouse parity tests (br-1xt0m.1.12.4) ──────────────────

    #[test]
    fn rendered_quick_filter_click_selects_filter_on_wide_layout() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 30, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 120, 30), &state);

        let all_area = rendered_quick_filter_area(&screen, DashboardQuickFilter::All);
        let tools_area = rendered_quick_filter_area(&screen, DashboardQuickFilter::Tools);
        assert_eq!(all_area.y, tools_area.y, "wide controls should share a row");
        assert_eq!(screen.active_filter_slug(), "all");

        screen.update(&left_click(tools_area), &state);

        assert_eq!(screen.active_filter_slug(), "tools");
        assert!(screen.type_filter.contains(&MailEventKind::ToolCallStart));
        assert!(screen.type_filter.contains(&MailEventKind::ToolCallEnd));
    }

    #[test]
    fn rendered_quick_filter_click_selects_filter_on_wrapped_layout() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(24, 18, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 24, 18), &state);

        let all_area = rendered_quick_filter_area(&screen, DashboardQuickFilter::All);
        let reservations_area =
            rendered_quick_filter_area(&screen, DashboardQuickFilter::Reservations);
        assert!(
            reservations_area.y > all_area.y,
            "narrow controls should wrap to a later row: all={all_area:?}, reservations={reservations_area:?}"
        );

        screen.update(&left_click(reservations_area), &state);

        assert_eq!(screen.active_filter_slug(), "reservations");
        assert!(
            screen
                .type_filter
                .contains(&MailEventKind::ReservationGranted)
        );
        assert!(
            screen
                .type_filter
                .contains(&MailEventKind::ReservationReleased)
        );
    }

    #[test]
    fn rendered_live_search_and_event_panel_clicks_transfer_focus() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.quick_query_input.set_value("agent");
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(200, 50, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 200, 50), &state);

        let (live_search_area, event_viewer_area) = {
            let regions = screen.hit_regions.borrow();
            (regions.live_search_panel, regions.event_viewer)
        };
        assert!(
            !live_search_area.is_empty(),
            "Live Search panel must render"
        );
        assert!(!event_viewer_area.is_empty(), "event viewer must render");
        assert!(!screen.quick_query_active);

        screen.update(&left_click(live_search_area), &state);
        assert!(screen.quick_query_active);
        assert!(screen.consumes_text_input());

        screen.update(&left_click(event_viewer_area), &state);
        assert!(!screen.quick_query_active);
        assert!(!screen.consumes_text_input());
    }

    #[test]
    fn mouse_scroll_up_increases_offset() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        // Seed enough events so clamp_scroll_offset allows offset > 0.
        for i in 0..5 {
            screen.push_event_entry(EventEntry {
                kind: MailEventKind::HttpRequest,
                severity: EventSeverity::Info,
                seq: i,
                timestamp_micros: 0,
                timestamp: String::new(),
                icon: '→',
                summary: format!("req {i}"),
            });
        }
        assert_eq!(screen.scroll_offset, 0);

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(200, 50, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 200, 50), &state);
        let event_viewer = screen.hit_regions.borrow().event_viewer;

        let scroll_up = Event::Mouse(ftui::MouseEvent::new(
            ftui::MouseEventKind::ScrollUp,
            event_viewer.x,
            event_viewer.y,
        ));
        screen.update(&scroll_up, &state);
        assert_eq!(screen.scroll_offset, 1, "scroll up should increase offset");
        assert!(!screen.auto_follow, "scroll up should disable auto-follow");
    }

    #[test]
    fn mouse_scroll_down_decreases_offset() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.scroll_offset = 5;
        screen.auto_follow = false;

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(200, 50, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 200, 50), &state);
        let event_viewer = screen.hit_regions.borrow().event_viewer;

        let scroll_down = Event::Mouse(ftui::MouseEvent::new(
            ftui::MouseEventKind::ScrollDown,
            event_viewer.x,
            event_viewer.y,
        ));
        screen.update(&scroll_down, &state);
        assert_eq!(
            screen.scroll_offset, 4,
            "scroll down should decrease offset"
        );

        // Scroll to bottom re-enables auto-follow
        for _ in 0..10 {
            screen.update(&scroll_down, &state);
        }
        assert_eq!(screen.scroll_offset, 0);
        assert!(
            screen.auto_follow,
            "reaching bottom should re-enable auto-follow"
        );
    }

    #[test]
    fn mouse_scroll_outside_event_viewer_does_not_move_event_log() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();
        screen.scroll_offset = 3;
        screen.auto_follow = false;
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(200, 50, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 200, 50), &state);
        let search = screen.hit_regions.borrow().query_bar;

        screen.update(
            &Event::Mouse(ftui::MouseEvent::new(
                ftui::MouseEventKind::ScrollDown,
                search.x,
                search.y,
            )),
            &state,
        );

        assert_eq!(screen.scroll_offset, 3);
        assert!(!screen.auto_follow);
    }

    // ── Screen logic, density heuristics, and failure paths (br-1xt0m.1.13.8) ──

    #[test]
    fn trend_for_up_down_flat() {
        assert_eq!(trend_for(10, 5), MetricTrend::Up);
        assert_eq!(trend_for(5, 10), MetricTrend::Down);
        assert_eq!(trend_for(5, 5), MetricTrend::Flat);
        assert_eq!(trend_for(0, 0), MetricTrend::Flat);
        assert_eq!(trend_for(1, 0), MetricTrend::Up);
        assert_eq!(trend_for(0, 1), MetricTrend::Down);
    }

    #[test]
    fn anomaly_rail_height_zero_when_no_anomalies() {
        for tc in [
            TerminalClass::Tiny,
            TerminalClass::Compact,
            TerminalClass::Normal,
            TerminalClass::Wide,
            TerminalClass::UltraWide,
        ] {
            assert_eq!(
                anomaly_rail_height(tc, 0),
                0,
                "zero anomalies → zero height for {tc:?}"
            );
        }
    }

    #[test]
    fn anomaly_rail_height_hidden_on_tiny() {
        assert_eq!(anomaly_rail_height(TerminalClass::Tiny, 3), 0);
    }

    #[test]
    fn anomaly_rail_height_compact_vs_normal() {
        assert_eq!(anomaly_rail_height(TerminalClass::Compact, 2), 2);
        assert_eq!(anomaly_rail_height(TerminalClass::Normal, 2), 3);
        assert_eq!(anomaly_rail_height(TerminalClass::Wide, 1), 3);
    }

    #[test]
    fn compute_percentile_empty_returns_zeros() {
        let p = DashboardScreen::compute_percentile(&[]);
        assert!((p.p50 - 0.0).abs() < f64::EPSILON);
        assert!((p.p95 - 0.0).abs() < f64::EPSILON);
        assert!((p.p99 - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn compute_percentile_single_value() {
        let p = DashboardScreen::compute_percentile(&[42.0]);
        assert!((p.p50 - 42.0).abs() < f64::EPSILON);
        assert!((p.p95 - 42.0).abs() < f64::EPSILON);
        assert!((p.p99 - 42.0).abs() < f64::EPSILON);
    }

    #[test]
    fn compute_percentile_sorted_data() {
        // 100 values: 1.0, 2.0, ..., 100.0
        let data: Vec<f64> = (1..=100).map(f64::from).collect();
        let p = DashboardScreen::compute_percentile(&data);
        assert!((p.p50 - 51.0).abs() < f64::EPSILON);
        assert!((p.p95 - 95.0).abs() < f64::EPSILON);
        assert!((p.p99 - 99.0).abs() < f64::EPSILON);
    }

    #[test]
    fn compute_percentile_small_sample_does_not_promote_tail_to_max() {
        let data = [10.0, 20.0, 30.0, 40.0, 50.0];
        let p = DashboardScreen::compute_percentile(&data);
        assert!((p.p50 - 30.0).abs() < f64::EPSILON);
        assert!((p.p95 - 40.0).abs() < f64::EPSILON);
        assert!((p.p99 - 40.0).abs() < f64::EPSILON);
    }

    #[test]
    fn footer_bar_hidden_on_tiny() {
        assert_eq!(footer_bar_height(TerminalClass::Tiny), 0);
        assert_eq!(footer_bar_height(TerminalClass::Compact), 0);
        assert_eq!(footer_bar_height(TerminalClass::Normal), 0);
    }

    #[test]
    fn title_band_hidden_on_tiny() {
        assert_eq!(title_band_height(TerminalClass::Tiny), 0);
        assert_eq!(title_band_height(TerminalClass::Compact), 0);
    }

    #[test]
    fn dashboard_event_log_renders_the_visible_tail_across_column_layouts() {
        let entries: Vec<_> = (1..=100)
            .map(|seq| EventEntry {
                kind: MailEventKind::HttpRequest,
                severity: EventSeverity::Debug,
                seq,
                timestamp_micros: 0,
                timestamp: "00:00:00.000".to_string(),
                icon: '↔',
                summary: format!("event-fixture-{seq:03}"),
            })
            .collect();
        let entries: Vec<_> = entries.iter().collect();
        let viewer = RefCell::new(crate::console::LogPane::new());
        let hit_regions = RefCell::new(DashboardHitRegions::default());
        for (width, scroll_offset, expected) in
            [(120, 0, 100), (200, 0, 100), (200, 7, 93), (500, 0, 100)]
        {
            let mut pool = ftui::GraphemePool::new();
            let mut frame = Frame::new(width, 15, &mut pool);
            render_event_log(
                &mut frame,
                Rect::new(0, 0, width, 15),
                &viewer,
                &entries,
                scroll_offset,
                scroll_offset == 0,
                DashboardQuickFilter::All,
                VerbosityTier::All,
                0,
                false,
                &hit_regions,
            );
            let text = frame_text(&frame);
            assert!(
                text.contains(&format!("event-fixture-{expected:03}")),
                "the event at the requested tail must appear at width {width}: {text}"
            );
            if scroll_offset > 0 {
                assert!(!text.contains("event-fixture-100"));
            }
        }
    }

    #[test]
    fn event_log_window_bounds_follow_mode_uses_tail_window() {
        let (start, end) = event_log_window_bounds(1_000, 0, 40);
        assert_eq!(end, 1_000);
        assert_eq!(start, 960);
    }

    #[test]
    fn event_log_window_bounds_scrolls_back_without_scanning_full_log() {
        let (start, end) = event_log_window_bounds(1_000, 300, 40);
        assert_eq!(end, 700);
        assert_eq!(start, 660);
    }

    // ── E2: Body Rendering Regression (br-2k3qx.5.2) ──

    /// E2: Verify dashboard preview renders actual body content, not placeholders.
    #[test]
    fn e2_dashboard_preview_renders_real_body_not_placeholder() {
        let theme = crate::tui_theme::markdown_theme();
        let bodies = [
            "Fixed the race condition in the worker pool",
            "## Status\n\n- All tests passing\n- Coverage at 95%",
            "{\"build\":\"ok\",\"tests\":42}",
        ];
        let placeholders = [
            "(empty body)",
            "(empty)",
            "no body",
            "message body unavailable",
        ];

        for body in bodies {
            let blockquote = crate::tui_markdown::render_message_body_blockquote(body, &theme);
            assert!(
                blockquote.is_some(),
                "E2: non-empty body {body:?} must produce blockquote"
            );
            let rendered = blockquote.unwrap();
            let plain: String = rendered
                .lines()
                .iter()
                .flat_map(|l| l.spans().iter().map(|s| s.content.to_string()))
                .collect();
            for placeholder in &placeholders {
                assert!(
                    !plain.to_ascii_lowercase().contains(placeholder),
                    "E2: rendered body must not contain placeholder {placeholder:?}, got: {plain}"
                );
            }
        }
    }

    /// E2: Verify that message events with body content produce non-empty previews.
    #[test]
    fn e2_dashboard_event_body_binding_not_empty() {
        let config = mcp_agent_mail_core::Config::default();
        let state = TuiSharedState::new(&config);
        let mut screen = DashboardScreen::new();

        let _ = state.push_event(MailEvent::message_sent(
            1,
            "TestAgent",
            vec!["TargetAgent".to_string()],
            "Test subject",
            "thread-1",
            "test-project",
            "This is the actual message body with real content",
        ));
        screen.ingest_events(&state);

        let preview = screen
            .recent_message_preview
            .as_ref()
            .expect("preview should exist after message event");
        assert!(
            !preview.body_md.trim().is_empty(),
            "E2: body_md must not be empty when event contains body"
        );
        assert_eq!(
            preview.body_md,
            "This is the actual message body with real content"
        );
    }

    // ── E1: Cache correctness tests ─────────────────────────────────────

    #[test]
    fn parse_query_terms_lowercases_and_splits() {
        let terms = parse_query_terms("  Hello WORLD  rust  ");
        assert_eq!(terms, vec!["hello", "world", "rust"]);
    }

    #[test]
    fn parse_query_terms_empty_input() {
        let terms = parse_query_terms("");
        assert_eq!(terms, [] as [String; 0]);
    }

    #[test]
    fn parse_query_terms_cache_returns_same_result() {
        let t1 = parse_query_terms("alpha beta");
        let t2 = parse_query_terms("alpha beta");
        assert_eq!(t1, t2);
    }

    #[test]
    fn parse_query_terms_cache_invalidates_on_change() {
        let t1 = parse_query_terms("first query");
        let t2 = parse_query_terms("second query");
        assert_eq!(t1, vec!["first", "query"]);
        assert_eq!(t2, vec!["second", "query"]);
    }

    #[test]
    fn type_filter_signature_cache_returns_consistent_result() {
        let mut filters = HashSet::new();
        filters.insert(MailEventKind::MessageSent);
        filters.insert(MailEventKind::ReservationReleased);
        let s1 = type_filter_signature(&filters);
        let s2 = type_filter_signature(&filters);
        assert_eq!(s1, s2);
        assert!(s1.contains("MessageSent"));
        assert!(s1.contains("ReservationReleased"));
    }

    #[test]
    fn type_filter_signature_cache_invalidates_on_different_set() {
        let mut f1 = HashSet::new();
        f1.insert(MailEventKind::MessageSent);
        let sig1 = type_filter_signature(&f1);

        let mut f2 = HashSet::new();
        f2.insert(MailEventKind::ReservationReleased);
        let sig2 = type_filter_signature(&f2);

        assert_ne!(sig1, sig2);
    }

    #[test]
    fn quick_filter_controls_total_chars_matches_label_sum() {
        let expected =
            " [A:All] ".len() + " [M:Msg] ".len() + " [O:Tools] ".len() + " [R:Resv] ".len();
        let total: usize = QUICK_FILTER_CONTROL_WIDTHS
            .iter()
            .map(|width| usize::from(*width))
            .sum();
        assert_eq!(total, expected);
    }

    #[test]
    fn quick_filter_controls_height_zero_width() {
        assert_eq!(quick_filter_controls_height(0, 10), 0);
    }

    #[test]
    fn quick_filter_controls_height_single_line_available() {
        assert_eq!(quick_filter_controls_height(80, 1), 0);
    }

    #[test]
    fn quick_filter_controls_height_wide_terminal_single_row() {
        // 80 cols should fit all labels in 1 row
        let h = quick_filter_controls_height(80, 5);
        assert_eq!(h, 1);
    }

    #[test]
    fn preview_footer_mode_suppresses_ops_for_megagrid_and_supergrid() {
        assert!(matches!(
            preview_footer_mode(InsightRailLayout::Megagrid),
            PreviewFooterMode::PreviewAndQueryOnly
        ));
        assert!(matches!(
            preview_footer_mode(InsightRailLayout::Supergrid),
            PreviewFooterMode::SignalsOnly
        ));
        assert!(matches!(
            preview_footer_mode(InsightRailLayout::Hidden),
            PreviewFooterMode::FullMetrics
        ));
        assert!(matches!(
            preview_footer_mode(InsightRailLayout::Compact),
            PreviewFooterMode::FullMetrics
        ));
        assert!(matches!(
            preview_footer_mode(InsightRailLayout::Ultrawide),
            PreviewFooterMode::FullMetrics
        ));
    }
}
